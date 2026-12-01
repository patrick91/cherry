import Foundation
import Testing
@testable import CherryMobileKit

@Test func picturesAndPDFsAnAgentNamesAreFoundAsTheMacMatchesThem() {
    let directory = "/Users/me/code/app"
    let text = """
    Here's the chart: ![Links by week](shots/links.png), and **`./report.PDF`**.
    Also see ~/Desktop/screen.jpg. And /tmp/a.gif!
    Not these: https://example.com/x.png, ../up.png, notes.md, .png, @mention.png
    file:///Users/me/My%20Pics/b.webp
    """
    #expect(SharedFiles.paths(in: text, directory: directory) == [
        "/Users/me/code/app/shots/links.png",
        "/Users/me/code/app/report.PDF",
        "~/Desktop/screen.jpg",
        "/tmp/a.gif",
        "/Users/me/My Pics/b.webp",
    ])
    // Without a folder, a relative path is left out.
    #expect(SharedFiles.paths(in: "shots/links.png ~/a.png", directory: nil) == ["~/a.png"])
}

@Test func anEntryShowsAtMostAFewAndAToolsLongListingNone() {
    let tool = TranscriptEntry(id: "t", kind: .tool, name: "Bash", summary: "ls shots", result: "a.png\nb.png\nc.png", status: .ok)
    #expect(SharedFiles.paths(in: [tool], directory: "/x").isEmpty)
    let saved = TranscriptEntry(id: "s", kind: .tool, name: "Bash", summary: "plot --out a.png", result: "Saved a.png", status: .ok)
    #expect(SharedFiles.paths(in: [saved], directory: "/x") == ["/x/a.png"])
    let many = TranscriptEntry(id: "m", kind: .assistant, text: (1...6).map { "/p/\($0).png" }.joined(separator: " "))
    #expect(SharedFiles.paths(in: [many], directory: nil).count == SharedFiles.maxShown)
    // Your own messages show their files already.
    let mine = TranscriptEntry(id: "u", kind: .user, text: "/tmp/a.png")
    #expect(SharedFiles.paths(in: [mine], directory: nil).isEmpty)
}

@Test func theDemoMacHandsOverOnlyFilesItsConversationNames() async throws {
    let connection = try await DemoMac(turnDuration: .seconds(1)).connect(to: DemoMac.endpoint)
    let png = try await connection.file(of: "demo-pi", path: "~/notes/links-by-week.png")
    #expect(png.starts(with: [0x89, 0x50, 0x4E, 0x47]))
    let pdf = try await connection.file(of: "demo-pi", path: "~/notes/link-report.pdf")
    #expect(pdf.starts(with: Array("%PDF-".utf8)))
    await #expect(throws: MacConnectionError.self) {
        try await connection.file(of: "demo-pi", path: "~/notes/other.png")
    }
}
