//! Program resume (OSC 7577,
//! https://www.superlogical.com/rex/docs/build/program-resume): a program
//! in a session tells its terminal, the holder, how to bring it back after
//! the session is gone (a restart, a log out, a lost holder), and the app
//! runs that command when the user restarts the tab.
//!
//! Each session gets a token of its own (`OSC7577_TOKEN`, made when the
//! holder starts it, never passed on from the holder's own environment), and
//! a report counts only with a `mac` made with it: text a program prints
//! (`cat`, a log, a remote host over ssh) cannot make one. A report is
//! verified by its `mac`, then its `time` (within `TIME_WINDOW` of this
//! clock, and not before the last one accepted for its `pid`); one that
//! fails either is ignored. Then it is parsed strictly, and its `pid` must
//! be a running process of this user that is the session's program or
//! below it; one that fails is rejected, which removes its owner's records.
//! A record goes when its owner sends `clear`, and `EXIT_GRACE` after its
//! owner exited (a program that quits just before the Mac shuts down keeps
//! it). Of the records, the one whose owner no other record's owner is an
//! ancestor of is the session's, the latest updated among several
//! (`current`). A holder running as root accepts none.
use crate::processes::{self, Recorded};
use cherry_protocol::ProgramResume;
use std::time::{Duration, Instant};

/// The variable the session's first process finds its token in.
pub const TOKEN_VARIABLE: &str = "OSC7577_TOKEN";
/// How far a report's `time` may be from this clock.
const TIME_WINDOW: u64 = 60;
/// How long a record outlives its owner (see the module's documentation).
pub const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How often owners are looked at while there are records.
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// The longest report taken, the whole sequence (the specification asks for
/// at least 2048 bytes), and the most `argv` elements (at least 64).
pub const MAX_SEQUENCE_BYTES: usize = 16 * 1024;
const MAX_ARGUMENTS: usize = 256;
/// Records kept, and the owners whose last accepted `time` is kept.
const MAX_RECORDS: usize = 16;
const MAX_TIMES: usize = 64;
/// The keys this implements, which `need` may name.
const KNOWN_KEYS: [&str; 6] = ["pid", "time", "argv", "cwd", "clear", "need"];
/// How deep the walk from an owner up to the session's program goes.
const MAX_ANCESTRY: usize = 128;

const PREFIX: &[u8] = b"\x1b]7577;";

struct Record {
    owner: Recorded,
    /// The owner and its ancestors up to the session's program.
    ancestry: Vec<libc::pid_t>,
    resume: ProgramResume,
    /// When the owner was first seen gone.
    gone_since: Option<Instant>,
}

pub struct Resume {
    token: Option<String>,
    /// The session's program.
    leader: libc::pid_t,
    /// The records, the one updated longest ago first.
    records: Vec<Record>,
    /// The last accepted `time` per owner, the oldest first.
    times: Vec<(libc::pid_t, u64)>,
    next_check: Option<Instant>,
}

/// What a report does once verified and parsed.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Set(ProgramResume),
    Clear,
}

/// Why a report has no effect, or removes its owner's records.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ignored,
    /// With the owner when it had a usable `pid`.
    Rejected(Option<libc::pid_t>),
    Accepted {
        pid: libc::pid_t,
        time: u64,
        action: Action,
    },
}

impl Resume {
    /// For a session whose token is `token` (None: the session has none and
    /// every report is ignored) and whose program is `leader`.
    pub fn new(token: Option<String>, leader: libc::pid_t) -> Self {
        Self {
            token,
            leader,
            records: Vec::new(),
            times: Vec::new(),
            next_check: None,
        }
    }

    /// The command that brings the session's program back, if any.
    pub fn current(&self) -> Option<ProgramResume> {
        let topmost = |record: &&Record| {
            !self.records.iter().any(|other| {
                other.owner.pid != record.owner.pid
                    && record.ancestry[1..].contains(&other.owner.pid)
            })
        };
        self.records
            .iter()
            .rev()
            .find(topmost)
            .map(|record| record.resume.clone())
    }

    /// Take a complete OSC 7577 sequence the program wrote; whether
    /// `current` may have changed.
    pub fn report(&mut self, sequence: &[u8], unix_now: u64) -> bool {
        let Some(token) = self.token.as_deref() else {
            return false;
        };
        let last_time = |pid| {
            self.times
                .iter()
                .find(|(owner, _)| *owner == pid)
                .map(|(_, time)| *time)
        };
        match check(sequence, token, unix_now, last_time) {
            Outcome::Ignored => false,
            Outcome::Rejected(owner) => owner.is_some_and(|pid| self.remove(pid)),
            Outcome::Accepted { pid, time, action } => {
                let set = match action {
                    Action::Set(resume) => match self.ancestry(pid) {
                        Some(ancestry) => Some((resume, ancestry)),
                        // Not the session's, or not this user's.
                        None => return self.remove(pid),
                    },
                    Action::Clear => None,
                };
                self.times.retain(|(owner, _)| *owner != pid);
                self.times.push((pid, time));
                if self.times.len() > MAX_TIMES {
                    self.times.remove(0);
                }
                let removed = self.remove(pid);
                let Some((mut resume, ancestry)) = set else {
                    return removed;
                };
                if resume.cwd.is_none() {
                    resume.cwd = processes::working_directory(pid)
                        .and_then(|path| path.into_os_string().into_string().ok())
                        .filter(|path| path.starts_with('/'));
                }
                // What the app's resume rules check the report against.
                resume.launch = processes::arguments(pid);
                resume.parents = ancestry[1..]
                    .iter()
                    .map(|&parent| processes::process_name(parent))
                    .collect();
                self.records.push(Record {
                    owner: Recorded::of(pid),
                    ancestry,
                    resume,
                    gone_since: None,
                });
                if self.records.len() > MAX_RECORDS {
                    self.records.remove(0);
                }
                self.next_check
                    .get_or_insert(Instant::now() + CHECK_INTERVAL);
                true
            }
        }
    }

    /// When `check_owners` is due next; None while there are no records.
    pub fn deadline(&self) -> Option<Instant> {
        self.next_check
    }

    /// Look at the owners when due: a record whose owner has been gone for
    /// `EXIT_GRACE` goes. Whether `current` may have changed.
    pub fn check_owners(&mut self, now: Instant) -> bool {
        if self.next_check.is_none_or(|due| now < due) {
            return false;
        }
        let before = self.records.len();
        self.records.retain_mut(|record| {
            if record.owner.runs() {
                record.gone_since = None;
                return true;
            }
            let since = *record.gone_since.get_or_insert(now);
            now.saturating_duration_since(since) < EXIT_GRACE
        });
        self.next_check = (!self.records.is_empty()).then(|| now + CHECK_INTERVAL);
        self.records.len() != before
    }

    fn remove(&mut self, pid: libc::pid_t) -> bool {
        let before = self.records.len();
        self.records.retain(|record| record.owner.pid != pid);
        self.records.len() != before
    }

    /// `pid` and its ancestors up to the session's program, when it is the
    /// program or below it and runs as this user; None otherwise.
    fn ancestry(&self, pid: libc::pid_t) -> Option<Vec<libc::pid_t>> {
        let user = unsafe { libc::getuid() };
        let mut chain = Vec::new();
        let mut at = pid;
        while chain.len() < MAX_ANCESTRY {
            let (parent, owner) = processes::parent_and_user(at)?;
            if owner != user || processes::is_zombie(at) {
                return None;
            }
            chain.push(at);
            if at == self.leader {
                return Some(chain);
            }
            if parent <= 1 || parent == at {
                return None;
            }
            at = parent;
        }
        None
    }
}

/// A new token: 32 characters of `[A-Za-z0-9_-]` (192 bits) from the
/// system's random source; None when it cannot give any.
pub fn new_token() -> Option<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 32];
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return None;
    }
    Some(
        bytes
            .iter()
            .map(|&byte| ALPHABET[usize::from(byte & 63)] as char)
            .collect(),
    )
}

/// Verify and parse one sequence. `last_time` gives the `time` of the last
/// report accepted for a pid.
fn check(
    sequence: &[u8],
    token: &str,
    unix_now: u64,
    last_time: impl Fn(libc::pid_t) -> Option<u64>,
) -> Outcome {
    if sequence.len() > MAX_SEQUENCE_BYTES {
        return Outcome::Ignored;
    }
    let Some(body) = sequence.strip_prefix(PREFIX).and_then(|rest| {
        rest.strip_suffix(b"\x07")
            .or_else(|| rest.strip_suffix(b"\x1b\\"))
    }) else {
        return Outcome::Ignored;
    };
    // The `mac` first: the last key, over everything before it.
    let Some(at) = body.windows(5).rposition(|window| window == b":mac=") else {
        return Outcome::Ignored;
    };
    let (signed, mac) = (&body[..at], &body[at + 5..]);
    if mac.len() != 64 || !mac.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Outcome::Ignored;
    }
    let mut input = Vec::with_capacity(signed.len() + 1 + token.len());
    input.extend_from_slice(signed);
    input.push(b':');
    input.extend_from_slice(token.as_bytes());
    let expected = hex(&sha256(&input));
    if expected
        .bytes()
        .zip(mac)
        .fold(0u8, |diff, (a, &b)| diff | (a ^ b))
        != 0
    {
        return Outcome::Ignored;
    }
    // Then the `time`, before anything else is read: exactly one, within
    // the window, and not before the owner's last.
    let pairs: Vec<&[u8]> = signed.split(|&b| b == b':').collect();
    let values = |key: &[u8]| -> Vec<&[u8]> {
        pairs
            .iter()
            .filter_map(|pair| pair.strip_prefix(key)?.strip_prefix(b"="))
            .collect()
    };
    let [time] = values(b"time")[..] else {
        return Outcome::Ignored;
    };
    let Some(time) = number(time) else {
        return Outcome::Ignored;
    };
    if time.abs_diff(unix_now) > TIME_WINDOW {
        return Outcome::Ignored;
    }
    let pid = match values(b"pid")[..] {
        [pid] => number(pid).and_then(|pid| libc::pid_t::try_from(pid).ok()),
        _ => None,
    };
    if pid.and_then(&last_time).is_some_and(|last| time < last) {
        return Outcome::Ignored;
    }
    let reject = Outcome::Rejected(pid);
    // Strictly now: every pair well formed, no key twice.
    let mut keys: Vec<&[u8]> = Vec::new();
    let (mut argv, mut cwd, mut clear, mut need) = (None, None, None, None);
    for pair in &pairs {
        let Some(equals) = pair.iter().position(|&b| b == b'=') else {
            return reject;
        };
        let (key, value) = (&pair[..equals], &pair[equals + 1..]);
        if key.is_empty()
            || !key.iter().all(u8::is_ascii_lowercase)
            || !value.iter().all(|&b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
            })
            || keys.contains(&key)
        {
            return reject;
        }
        keys.push(key);
        match key {
            b"argv" => argv = Some(value),
            b"cwd" => cwd = Some(value),
            b"clear" => clear = Some(value),
            b"need" => need = Some(value),
            _ => {}
        }
    }
    let Some(pid) = pid.filter(|&pid| pid > 0) else {
        return reject;
    };
    if let Some(need) = need {
        let known = need
            .split(|&b| b == b',')
            .all(|key| KNOWN_KEYS.iter().any(|known| known.as_bytes() == key));
        if !known {
            return reject;
        }
    }
    let action = match (argv, clear) {
        (None, Some(b"1")) if cwd.is_none() => Action::Clear,
        (Some(argv), None) => {
            let Some(argv) = arguments(argv) else {
                return reject;
            };
            let cwd = match cwd {
                None => None,
                Some(cwd) => match text(cwd).filter(|cwd| cwd.starts_with('/')) {
                    Some(cwd) => Some(cwd),
                    None => return reject,
                },
            };
            Action::Set(ProgramResume {
                argv,
                cwd_reported: cwd.is_some(),
                cwd,
                launch: None,
                parents: Vec::new(),
            })
        }
        _ => return reject,
    };
    Outcome::Accepted { pid, time, action }
}

/// `[1-9][0-9]*` as a number; None for anything else or one too large.
fn number(value: &[u8]) -> Option<u64> {
    if value.first().is_none_or(|&b| !(b'1'..=b'9').contains(&b))
        || !value.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

/// `argv`'s elements, each checked; None when one is not allowed.
fn arguments(value: &[u8]) -> Option<Vec<String>> {
    let elements: Vec<&[u8]> = value.split(|&b| b == b',').collect();
    if elements.len() > MAX_ARGUMENTS {
        return None;
    }
    let argv = elements
        .into_iter()
        .map(text)
        .collect::<Option<Vec<String>>>()?;
    let program = argv.first()?;
    // A bare name looked up on PATH, or an absolute path; never relative.
    let allowed = if program.contains('/') {
        program.starts_with('/')
    } else {
        !program.is_empty() && !program.starts_with('-')
    };
    allowed.then_some(argv)
}

/// Base64 (padding optional, but right when present) of UTF-8 text without
/// control characters.
fn text(value: &[u8]) -> Option<String> {
    let text = String::from_utf8(decode_base64(value)?).ok()?;
    (!text.chars().any(|c| c.is_control())).then_some(text)
}

fn decode_base64(value: &[u8]) -> Option<Vec<u8>> {
    let unpadded = value
        .strip_suffix(b"==")
        .or_else(|| value.strip_suffix(b"="))
        .unwrap_or(value);
    if unpadded.len() != value.len() && !value.len().is_multiple_of(4) || unpadded.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(unpadded.len() / 4 * 3 + 2);
    let (mut bits, mut count) = (0u32, 0);
    for &byte in unpadded {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    Some(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// SHA-256 (FIPS 180-4).
pub fn sha256(message: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut data = message.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&((message.len() as u64) * 8).to_be_bytes());
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [
                t1.wrapping_add(t2),
                v[0],
                v[1],
                v[2],
                v[3].wrapping_add(t1),
                v[4],
                v[5],
                v[6],
            ];
        }
        for (state, value) in h.iter_mut().zip(v) {
            *state = state.wrapping_add(value);
        }
    }
    let mut out = [0u8; 32];
    for (bytes, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *bytes = word.to_be_bytes();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";
    const NOW: u64 = 1795543200;

    fn osc(body: &str) -> Vec<u8> {
        format!("\x1b]7577;{body}\x1b\\").into_bytes()
    }

    /// `keys` signed with `TOKEN`.
    fn signed(keys: &str) -> Vec<u8> {
        let mac = hex(&sha256(format!("{keys}:{TOKEN}").as_bytes()));
        osc(&format!("{keys}:mac={mac}"))
    }

    fn checked(sequence: &[u8]) -> Outcome {
        check(sequence, TOKEN, NOW, |_| None)
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn the_specifications_reports_are_accepted() {
        // Its examples, with their macs, as published.
        let neovim = osc("pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b");
        assert_eq!(
            checked(&neovim),
            Outcome::Accepted {
                pid: 74877,
                time: NOW,
                action: Action::Set(ProgramResume {
                    argv: vec![
                        "nvim".into(),
                        "-S".into(),
                        "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into()
                    ],
                    cwd: None,
                    cwd_reported: false,
                    launch: None,
                    parents: Vec::new(),
                }),
            }
        );
        let clear = osc("pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93");
        assert!(matches!(
            checked(&clear),
            Outcome::Accepted {
                action: Action::Clear,
                ..
            }
        ));
        let lazygit = osc("pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1");
        let Outcome::Accepted {
            action: Action::Set(resume),
            ..
        } = checked(&lazygit)
        else {
            panic!("lazygit's report was not accepted");
        };
        assert_eq!(resume.cwd.as_deref(), Some("/home/user/src/project"));
        assert!(resume.cwd_reported);
        // Ended with BEL too.
        let mut bel = neovim.clone();
        bel.truncate(bel.len() - 2);
        bel.push(0x07);
        assert!(matches!(checked(&bel), Outcome::Accepted { .. }));
    }

    #[test]
    fn reports_that_fail_the_mac_or_time_are_ignored() {
        let zeros = "0".repeat(64);
        for sequence in [
            osc(&format!("pid=74877:time={NOW}:argv=bnZpbQ==:mac={zeros}")),
            osc(&format!("pid=74877:time={NOW}:argv=bnZpbQ==")),
            // Signed with another token.
            {
                let keys = format!("pid=74877:time={NOW}:argv=bnZpbQ==");
                let mac = hex(&sha256(
                    format!("{keys}:other-token-of-22-chars").as_bytes(),
                ));
                osc(&format!("{keys}:mac={mac}"))
            },
            // The mac not last.
            {
                let keys = format!("pid=74877:time={NOW}:argv=bnZpbQ==");
                let mac = hex(&sha256(format!("{keys}:{TOKEN}").as_bytes()));
                osc(&format!("mac={mac}:{keys}"))
            },
            signed("pid=74877:time=1000000000:argv=bnZpbQ=="),
            signed("pid=74877:argv=bnZpbQ=="),
            signed(&format!("pid=74877:time={NOW}:time={NOW}:argv=bnZpbQ==")),
            signed(&format!("pid=74877:time={}:argv=bnZpbQ==", NOW + 61)),
            // Cut short.
            signed(&format!("pid=74877:time={NOW}:argv=bnZpbQ=="))[..40].to_vec(),
        ] {
            assert_eq!(
                checked(&sequence),
                Outcome::Ignored,
                "{:?}",
                String::from_utf8_lossy(&sequence)
            );
        }
        // A report older than the owner's last accepted one.
        let older = signed(&format!("pid=74877:time={}:argv=bnZpbQ==", NOW - 1));
        assert_eq!(check(&older, TOKEN, NOW, |_| Some(NOW)), Outcome::Ignored);
        assert!(matches!(
            check(&older, TOKEN, NOW, |_| Some(NOW - 1)),
            Outcome::Accepted { .. }
        ));
    }

    #[test]
    fn verified_reports_that_break_a_rule_are_rejected_for_their_owner() {
        for keys in [
            "argv=Li9ydW4uc2g=",              // ./run.sh, relative
            "argv=bnZpbQ==:clear=1",          // both
            "argv=bnZpbQ==:cwd=cHJvamVjdA==", // a relative cwd
            "argv=bnZpbQ==:need=later",       // a key this does not implement
            "argv=",                          // no program
            "argv=LWk=",                      // -i, a bare name starting with -
            "argv=bnZpbQ=:",                  // wrong padding, and an empty pair
            "argv=bnZpbQ=",                   // wrong padding
            "argv=bnZpbQ==,Cg==",             // a newline
            "argv=bnZpbQ==:argv=bnZpbQ==",    // a key twice
            "clear=2",
            "cwd=Lw==", // neither argv nor clear
            "argv=bnZpbQ==:Key=x",
        ] {
            let sequence = signed(&format!("pid=74877:time={NOW}:{keys}"));
            assert_eq!(checked(&sequence), Outcome::Rejected(Some(74877)), "{keys}");
        }
        // No usable pid: nothing to remove.
        let sequence = signed(&format!("pid=0:time={NOW}:argv=bnZpbQ=="));
        assert_eq!(checked(&sequence), Outcome::Rejected(None));
        // `need` naming keys this implements, unknown keys and an empty
        // argument are fine.
        let sequence = signed(&format!(
            "pid=74877:time={NOW}:need=argv,cwd:future=x:argv=L2Jpbi9zaA==,"
        ));
        let Outcome::Accepted {
            action: Action::Set(resume),
            ..
        } = checked(&sequence)
        else {
            panic!("not accepted");
        };
        assert_eq!(resume.argv, ["/bin/sh", ""]);
    }

    /// A process of this test's that has the test as its ancestor.
    fn child() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    }

    #[test]
    fn records_belong_to_the_sessions_processes_and_outlive_them_briefly() {
        let me = unsafe { libc::getpid() };
        let mut child = child();
        let pid = child.id() as libc::pid_t;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let report = |keys: &str| {
            let keys = format!("pid={pid}:time={now}:{keys}");
            let mac = hex(&sha256(format!("{keys}:{TOKEN}").as_bytes()));
            osc(&format!("{keys}:mac={mac}"))
        };
        // Another session's token takes nothing.
        let mut other = Resume::new(Some("another-token-of-the-right-size".into()), me);
        assert!(!other.report(&report("argv=bnZpbQ=="), now));
        // A process outside the session is refused.
        let mut outside = Resume::new(Some(TOKEN.into()), pid + 100_000);
        assert!(!outside.report(&report("argv=bnZpbQ=="), now));
        assert_eq!(outside.current(), None);

        let mut resume = Resume::new(Some(TOKEN.into()), me);
        assert!(resume.report(&report("argv=bnZpbQ=="), now));
        let current = resume.current().unwrap();
        assert_eq!(current.argv, ["nvim"]);
        // Its directory, read from the process, as the report gave none.
        assert_eq!(
            current.cwd.map(std::path::PathBuf::from),
            Some(std::env::current_dir().unwrap())
        );
        assert!(!current.cwd_reported);
        // How the reporter was started, and what runs it, for the app's
        // resume rules.
        assert_eq!(
            current.launch.as_deref(),
            Some(&["sleep".to_string(), "30".to_string()][..])
        );
        assert_eq!(current.parents, [processes::process_name(me)]);
        // The session's program's own record comes before its child's.
        let keys = format!("pid={me}:time={now}:argv=dmlt");
        let mac = hex(&sha256(format!("{keys}:{TOKEN}").as_bytes()));
        assert!(resume.report(&osc(&format!("{keys}:mac={mac}")), now));
        assert!(resume.report(&report("argv=bnZpbQ==,LVI="), now));
        assert_eq!(resume.current().unwrap().argv, ["vim"]);
        let keys = format!("pid={me}:time={now}:clear=1");
        let mac = hex(&sha256(format!("{keys}:{TOKEN}").as_bytes()));
        assert!(resume.report(&osc(&format!("{keys}:mac={mac}")), now));
        assert_eq!(resume.current().unwrap().argv, ["nvim", "-R"]);
        // A rejected report removes its owner's record.
        assert!(resume.report(&report("argv=Li9ydW4uc2g="), now));
        assert_eq!(resume.current(), None);
        assert!(resume.report(&report("argv=bnZpbQ=="), now));

        // Gone, it is kept for `EXIT_GRACE`, then goes.
        child.kill().unwrap();
        child.wait().unwrap();
        let start = resume.deadline().unwrap();
        assert!(!resume.check_owners(start));
        assert!(resume.current().is_some());
        assert!(!resume.check_owners(start + CHECK_INTERVAL));
        assert!(resume.check_owners(start + EXIT_GRACE + CHECK_INTERVAL));
        assert_eq!(resume.current(), None);
        assert_eq!(resume.deadline(), None);
    }

    #[test]
    fn tokens_are_long_random_and_of_the_allowed_characters() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }
}
