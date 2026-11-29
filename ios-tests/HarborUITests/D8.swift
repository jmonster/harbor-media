import XCTest

/// Harbor's iOS development build (loaded from Metro by `scripts/hm check d8`)
/// publishing a video post until both servers' nodes hold it, then, after the
/// app is reinstalled with nothing stored, playing the post from the network.
final class D8: XCTestCase {
    let app = XCUIApplication(bundleIdentifier: "org.futo.polycentric.dev")

    override func setUp() {
        continueAfterFailure = false
        // The host script opened the development build at Metro's bundle.
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 60), "Harbor is not running")
    }

    private func element(_ query: XCUIElementQuery, _ id: String, timeout: TimeInterval = 60) -> XCUIElement {
        let e = query[id].firstMatch
        XCTAssertTrue(e.waitForExistence(timeout: timeout), "no \(id) within \(Int(timeout)) s:\n\(app.debugDescription.prefix(4000))")
        return e
    }

    private func any(_ id: String, timeout: TimeInterval = 60) -> XCUIElement {
        element(app.descendants(matching: .any), id, timeout: timeout)
    }

    /// Taps `target` until `next` appears: React Native ignores taps while a screen is still mounting.
    private func tap(_ target: XCUIElement, until next: XCUIElement, timeout: TimeInterval = 60) {
        let deadline = Date().addingTimeInterval(timeout)
        while !next.exists {
            XCTAssertLessThan(Date(), deadline, "\(next) did not appear after tapping \(target):\n\(app.debugDescription.prefix(4000))")
            if target.exists && target.isHittable { target.tap() }
            _ = next.waitForExistence(timeout: 3)
        }
    }

    private func createIdentity(_ name: String) {
        tap(any("Create new identity", timeout: 120), until: app.textFields["Enter display name"].firstMatch)
        let field = element(app.textFields, "Enter display name")
        field.tap()
        field.typeText(name)
        any("Continue").tap()
    }

    /// The system photo picker runs in another process: its grid cells carry no
    /// accessibility labels and element taps on it are not delivered, so it is
    /// driven by position, from its navigation bar down.
    private func pickFirstVideo() {
        let nav = app.navigationBars["Videos"].firstMatch
        let segment = app.segmentedControls["Videos"].firstMatch
        XCTAssertTrue(segment.waitForExistence(timeout: 30), "no photo picker:\n\(app.debugDescription.prefix(4000))")
        let videos = app.buttons["Videos"].firstMatch
        if !videos.isSelected { videos.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap() }
        // The one-time privacy notice above the grid moves it down; close it.
        let close = app.buttons["Close"].firstMatch
        if close.waitForExistence(timeout: 3) {
            close.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
            _ = close.waitForNonExistence(timeout: 5)
        }
        let window = app.windows.firstMatch
        window.coordinate(withNormalizedOffset: .zero).withOffset(CGVector(dx: 72, dy: segment.frame.maxY + 90)).tap()
        // The picked video is attached once the picker closes ("Published" later proves it was).
        XCTAssertTrue(segment.waitForNonExistence(timeout: 30), "the picker stayed open")
        _ = nav
    }

    func testPublish() {
        createIdentity("D8 \(Int(Date().timeIntervalSince1970) % 100_000)")
        tap(any("New post"), until: app.descendants(matching: .any)["composeSubmit"].firstMatch)
        let text = element(app.textViews, "What's on your mind?")
        text.tap()
        text.typeText("A D8 clip")
        any("Attach video").tap()
        pickFirstVideo()
        any("composeSubmit").tap()
        // Published: both servers' nodes hold every piece.
        XCTAssertTrue(app.staticTexts["Published"].waitForExistence(timeout: 120), "no Published toast:\n\(app.debugDescription.prefix(4000))")
    }

    func testPlayFromNetwork() {
        createIdentity("D8 viewer")
        // The feed shows the post (from its server); tapping it opens the post, tapping its video shows AVKit's controls.
        let video = any("post-media", timeout: 120)
        let play = app.buttons["Play"].firstMatch
        tap(video, until: play)
        play.tap()
        // A fresh install holds no bytes: every frame comes from the servers' nodes through the loopback
        // endpoint. The fixture is a moving test pattern with a burned-in timecode, and AVKit keeps a still
        // frame (with its controls shown) while paused, so frames that keep changing mean it is playing.
        var frames: [Data] = []
        var changes = 0
        let playing = NSPredicate { _, _ in
            let frame = video.screenshot().pngRepresentation
            if let last = frames.last, last != frame { changes += 1 } else if !frames.isEmpty { changes = 0 }
            frames.append(frame)
            return changes >= 3
        }
        let result = XCTWaiter().wait(for: [XCTNSPredicateExpectation(predicate: playing, object: nil)], timeout: 60)
        XCTAssertEqual(result, .completed, "the video's frames stopped changing after \(frames.count) captures:\n\(app.debugDescription.prefix(3000))")
    }
}
