import Foundation
import Testing
@testable import CherryMobileKit

@Test func anUploadsNameIsOneWordTheGatewayTakes() {
    #expect(Attachments.uploadName("IMG_1234.HEIC") == "IMG_1234.HEIC")
    #expect(Attachments.uploadName("Screen Shot 2026-12-01 at 9.41.png") == "Screen_Shot_2026-12-01_at_9.41.png")
    #expect(Attachments.uploadName("../.ssh/authorized_keys") == "_.ssh_authorized_keys")
    #expect(Attachments.uploadName("-rf") == "rf")
    // Decomposed é is a letter and a combining mark, which the gateway's
    // check of letters refuses: only ASCII is kept.
    #expect(Attachments.uploadName("re\u{301}sume\u{301}.pdf") == "re_sume_.pdf")
    #expect(Attachments.uploadName("$(id)") == "__id_")
    #expect(Attachments.uploadName("...") == "file")
    #expect(Attachments.uploadName("") == "file")
    #expect(Attachments.uploadName(String(repeating: "a", count: 300)).utf8.count == 120)
}

@Test func aMessageNamesItsFilesAndReadsBackAsTextAndNames() {
    let paths = [
        "/Users/me/Library/Caches/cherry-host/uploads/4f1c/IMG_1.jpg",
        "/Users/me/Library/Caches/cherry-host/uploads/9a2b/notes.pdf",
    ]
    let message = Attachments.message("  What's wrong here?\n", paths: paths)
    #expect(message == "What's wrong here?\n\n" + paths.joined(separator: "\n"))
    let split = Attachments.split(message)
    #expect(split.text == "What's wrong here?")
    #expect(split.files == paths)

    #expect(Attachments.message("", paths: [paths[0]]) == paths[0])
    #expect(Attachments.split(paths[0]).text == "")
    // A path someone typed that isn't an upload stays text.
    let typed = "Look at /Users/me/code/app.swift\n/tmp/cherry-host/x"
    #expect(Attachments.split(typed).text == typed)
    #expect(Attachments.split(typed).files.isEmpty)
}

@Test func timesShowAboveTheFirstMessageAndAfterAnHoursPause() {
    func entry(_ id: String, _ kind: TranscriptEntry.Kind, _ time: String?) -> TranscriptEntry {
        TranscriptEntry(id: id, kind: kind, time: time, text: id)
    }
    let entries = [
        entry("tool-first", .tool, "2026-12-01T08:00:00Z"),
        entry("a", .user, "2026-12-01T09:00:00.123Z"),
        entry("b", .assistant, "2026-12-01T09:59:59Z"),
        // A tool call in a pause counts for nothing.
        entry("t", .tool, "2026-12-01T10:30:00Z"),
        entry("c", .user, "2026-12-01T10:59:59Z"),
        entry("d", .assistant, "2026-12-01T12:00:00Z"),
        entry("e", .user, nil),
    ]
    // c is exactly an hour after b: no time; d is more than an hour after c.
    #expect(ConversationTimes.shown(in: entries) == ["a", "d"])
}

@Test func aTimesLabelSaysTheDayAsAChatListDoes() throws {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = try #require(TimeZone(identifier: "Europe/London"))
    calendar.locale = Locale(identifier: "en_GB")
    let now = try #require(ISO8601DateFormatter().date(from: "2026-12-01T15:00:00Z"))
    func label(_ iso: String) throws -> String {
        ConversationTimes.label(try #require(ISO8601DateFormatter().date(from: iso)), now: now, calendar: calendar)
    }
    #expect(try label("2026-12-01T09:41:00Z").hasPrefix("Today "))
    #expect(try label("2026-11-30T23:59:00Z").hasPrefix("Yesterday "))
    #expect(try !label("2026-11-27T10:00:00Z").hasPrefix("Yesterday"))
    #expect(try label("2025-06-01T10:00:00Z").contains("2025"))
}

@Test func theDemoMacAnswersAnUploadWithAPathTheMessageNames() async throws {
    let connection = try await DemoMac().connect(to: DemoMac.endpoint)
    let path = try await connection.upload(Data([1, 2, 3]), name: "Photo 1.jpg")
    #expect(path.hasSuffix("/Photo_1.jpg"))
    #expect(Attachments.split(Attachments.message("hi", paths: [path])).files == [path])
}
