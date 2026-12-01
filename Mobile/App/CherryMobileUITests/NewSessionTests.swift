import XCTest

/// New Session against the Demo Mac: compose, Start, and the new agent's
/// conversation opens with the first message and the agent's answer.
@MainActor
final class NewSessionTests: XCTestCase {
    private var app: XCUIApplication!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false
        XCUIDevice.shared.orientation = .portrait
    }

    override func tearDown() {
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
        app?.terminate()
        super.tearDown()
    }

    func testStartingAnAgentOpensItsConversation() {
        app = XCUIApplication()
        app.launchArguments = ["-screen", "inbox", "-demoTurnSeconds", "2"]
        app.launch()
        let compose = app.buttons["new-session"]
        XCTAssertTrue(compose.waitForExistence(timeout: 8))
        let enabled = XCTNSPredicateExpectation(predicate: NSPredicate(format: "isEnabled == true"), object: compose)
        XCTAssertEqual(XCTWaiter.wait(for: [enabled], timeout: 8), .completed)
        compose.tap()

        let message = app.descendants(matching: .any)["new-session-message"].firstMatch
        XCTAssertTrue(message.waitForExistence(timeout: 4))
        message.tap()
        message.typeText("Write the release notes")
        app.buttons["start-session"].tap()

        // The sheet closed on the new session's conversation: the message,
        // then the demo agent's answer to it.
        XCTAssertTrue(app.descendants(matching: .any)["conversation"].firstMatch.waitForExistence(timeout: 8))
        XCTAssertTrue(app.staticTexts["Write the release notes"].firstMatch.waitForExistence(timeout: 4))
        XCTAssertTrue(app.staticTexts["(claude in the demo) Done: Write the release notes"].firstMatch.waitForExistence(timeout: 8))
    }
}
