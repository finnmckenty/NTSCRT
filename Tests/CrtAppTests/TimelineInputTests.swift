import XCTest
import Metal
import CrtCore
@testable import CrtApp

final class TimelineInputTests: XCTestCase {
    @MainActor
    func testDownstreamVideoEditReleasesOnlyTheCurrentPlaybackInput() async throws {
        guard !AppState.frameCacheOff else { throw XCTSkip("Frame cache disabled") }
        let context = try MetalContext()
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
        let still = try loadTexture(url: root.appendingPathComponent("TestAssets/testpattern.png"),
                                    device: context.device)
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString + ".mp4")
        defer { try? FileManager.default.removeItem(at: url) }
        let movie = Mp4Exporter.Settings(outputURL: url, outputWidth: 160, outputHeight: 90,
                                          downscale: nil, presetPath: "", shaderEnabled: false,
                                          glitch: nil, digital: nil)
        try await Mp4Exporter(context: context).exportStill(source: still, totalFrames: 3, fps: 24,
            paramValues: [:], settings: movie, progress: { _ in })
        let state = try AppState(context: context, presetsRoot: FileManager.default.temporaryDirectory)
        state.sourceURL = url
        for _ in 0..<500 where state.sourceTexture == nil { try await Task.sleep(for: .milliseconds(10)) }
        let texture = try XCTUnwrap(state.sourceTexture)
        state.downscaleEnabled = false
        state.digitalEnabled = true
        state.timelineEnabled = true
        state.setKeyframeAtPlayhead()
        state.moveKeyframe(id: try XCTUnwrap(state.timelineKeys.first?.id), to: 0.5)
        let stamp = state.currentCacheStamp
        XCTAssertTrue(state.chainInputCache.insert(frame: 1, texture: texture, stamp: stamp))
        state.currentFrameIndex = 1
        for _ in 0..<500 where state.cachedChainInput == nil { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertTrue(state.cachedChainInput === texture)
        XCTAssertNotEqual(state.frameCounter, state.currentFrameIndex + 1)
        state.setGlitchValue("tape_wear", 0.346)
        XCTAssertNil(state.cachedChainInput)
        XCTAssertEqual(state.currentCacheStamp, stamp)
        XCTAssertTrue(state.chainInputCache.lookup(frame: 1, stamp: stamp) === texture)
    }

    func testParkedEditsInvalidateOnlyDependentStages() throws {
        let state = try AppState(context: MetalContext(), presetsRoot: FileManager.default.temporaryDirectory)
        state.timelineEnabled = true
        state.setKeyframeAtPlayhead()
        let generation = state.ntscGeneration
        let digital = try XCTUnwrap(state.digitalHistory?.id)
        let receiver = try XCTUnwrap(state.glitchHistory?.id)

        state.setParam("BOOST", 2.5)
        XCTAssertEqual(state.ntscGeneration, generation)
        XCTAssertEqual(state.glitchHistory?.id, receiver)
        state.setGlitchValue("tape_wear", 0.346)
        XCTAssertEqual(state.ntscGeneration, generation)
        XCTAssertEqual(state.digitalHistory?.id, digital)
        XCTAssertNotEqual(state.glitchHistory?.id, receiver)

        state.setDigitalValue("quality", 0.12)
        XCTAssertEqual(state.ntscGeneration, generation + 1)
        XCTAssertNotEqual(state.digitalHistory?.id, digital)
        state.setNtscValue("random_seed", 40)
        XCTAssertEqual(state.ntscGeneration, generation + 2)
        let id = try XCTUnwrap(state.timelineKeys.first?.id)
        state.moveKeyframe(id: id, to: 0.4)
        XCTAssertEqual(state.ntscGeneration, generation + 3)
        state.setKeyframeEasing(id: id, .hold)
        XCTAssertEqual(state.ntscGeneration, generation + 4)
        state.setKeyframeAtPlayhead()
        XCTAssertEqual(state.ntscGeneration, generation + 5)
        state.deleteKeyframe(id: id)
        XCTAssertEqual(state.ntscGeneration, generation + 6)
    }

    func testNTSCScalarTypesAndLegacyKeys() {
        let key = Keyframe(t: 0, shaderParams: [:], ntscValues: ["enabled": true])
        var edited = key
        edited.ntscValues["enabled"] = 1
        XCTAssertFalse(key.hasSameChainInput(as: edited))
        edited = key
        edited.glitchValues["tape_wear"] = 0.5
        XCTAssertTrue(key.hasSameChainInput(as: edited))
        edited.digitalValues["quality"] = 0.5
        XCTAssertFalse(key.hasSameChainInput(as: edited))
    }
}
