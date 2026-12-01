import CherryMobileKit
import CryptoKit
import PDFKit
import SwiftUI

/// Reads a file of the session from its Mac (`AppModel.file`, `cherry host
/// file`): a picture or PDF its agent named, or one of the uploads.
typealias SharedFileLoader = @MainActor (_ path: String) async throws -> Data

/// How a conversation's rows reach its files: `scope` (the session's)
/// keys the cache, `load` reads one from the Mac and `open` shows it in
/// Quick Look, presented by the conversation, not a row: a row is drawn
/// again whenever the conversation changes, which would close it.
struct SharedFileAccess {
    let scope: String
    let load: SharedFileLoader
    let open: @MainActor (URL) -> Void
}

/// The files read for the conversation, kept while the app runs so a row
/// drawn again shows its preview at once: a thumbnail to show, and a copy
/// in the app's temporary folder for Quick Look (by the file's name, which
/// tells Quick Look its type).
@MainActor
enum SharedFileCache {
    struct Loaded {
        let thumbnail: UIImage
        let url: URL
    }

    private static var loaded: [String: Loaded] = [:]
    private static var loading: [String: Task<Loaded, Error>] = [:]

    static func cached(_ key: String) -> Loaded? { loaded[key] }

    /// The file at `path` as `key` names it (its session and path), read
    /// once however many rows ask.
    static func load(_ path: String, key: String, with loader: @escaping SharedFileLoader) async throws -> Loaded {
        if let done = loaded[key] { return done }
        if let running = loading[key] { return try await running.value }
        let task = Task<Loaded, Error> {
            let data = try await loader(path)
            let made = try await Task.detached(priority: .userInitiated) { try Self.make(data, path: path, key: key) }.value
            return made
        }
        loading[key] = task
        defer { loading[key] = nil }
        let done = try await task.value
        loaded[key] = done
        return done
    }

    private nonisolated static func make(_ data: Data, path: String, key: String) throws -> Loaded {
        let thumbnail: UIImage?
        if SharedFiles.isPDF(path) {
            thumbnail = PDFDocument(data: data)?.page(at: 0)?.thumbnail(of: CGSize(width: 720, height: 720), for: .mediaBox)
        } else {
            thumbnail = SentImages.image(data)
        }
        guard let thumbnail else { throw MacConnectionError.failed("The file isn't a picture or a PDF this iPhone can show.") }
        let digest = SHA256.hash(data: Data(key.utf8)).map { String(format: "%02x", $0) }.joined()
        let folder = FileManager.default.temporaryDirectory
            .appendingPathComponent("Shared Files", isDirectory: true)
            .appendingPathComponent(String(digest.prefix(32)), isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let url = folder.appendingPathComponent((path as NSString).lastPathComponent)
        try data.write(to: url, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        return Loaded(thumbnail: thumbnail, url: url)
    }
}

/// Pictures and PDFs of a message or a run of tool calls, one under another.
struct SharedFilesView: View {
    let paths: [String]
    let access: SharedFileAccess

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(paths, id: \.self) { path in
                SharedFilePreview(path: path, access: access)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A picture or the first page of a PDF from the Mac, in a box that keeps
/// its size while it loads (the list's rows don't jump); a tap opens it in
/// Quick Look. One the Mac won't hand over shows as its name.
struct SharedFilePreview: View {
    let path: String
    let access: SharedFileAccess

    @State private var loaded: SharedFileCache.Loaded?
    @State private var failure: String?

    static let size = CGSize(width: 260, height: 170)

    init(path: String, access: SharedFileAccess) {
        self.path = path
        self.access = access
        _loaded = State(initialValue: SharedFileCache.cached(Self.key(access.scope, path)))
    }

    private static func key(_ scope: String, _ path: String) -> String { scope + "\u{1F}" + path }

    private var name: String { (path as NSString).lastPathComponent }

    var body: some View {
        Group {
            if let failure {
                Label(name, systemImage: SharedFiles.isPDF(path) ? "doc" : "photo")
                    .font(.footnote)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .background(Color(.secondarySystemFill), in: Capsule())
                    .accessibilityHint(failure)
                    .accessibilityIdentifier("shared-file-unavailable")
            } else {
                Button {
                    if let url = loaded?.url { access.open(url) }
                } label: {
                    preview
                }
                .buttonStyle(.plain)
                .disabled(loaded == nil)
                .accessibilityLabel(name)
                .accessibilityIdentifier("shared-file")
            }
        }
        .task(id: path) {
            guard loaded == nil else { return }
            do {
                loaded = try await SharedFileCache.load(path, key: Self.key(access.scope, path), with: access.load)
            } catch is CancellationError {
            } catch {
                failure = error.localizedDescription
            }
        }
    }

    private var preview: some View {
        ZStack(alignment: .bottomLeading) {
            Color(.secondarySystemFill)
            if let loaded {
                Image(uiImage: loaded.thumbnail)
                    .resizable()
                    .scaledToFill()
                    .frame(width: Self.size.width, height: Self.size.height)
                    .clipped()
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            if SharedFiles.isPDF(path) {
                Label(name, systemImage: "doc.richtext")
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(.thinMaterial, in: Capsule())
                    .padding(8)
            }
        }
        .frame(width: Self.size.width, height: Self.size.height)
        .clipShape(.rect(cornerRadius: 14))
        .overlay(RoundedRectangle(cornerRadius: 14).strokeBorder(Color.primary.opacity(0.08)))
        .contentShape(.rect(cornerRadius: 14))
    }
}
