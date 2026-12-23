import XCTest
import CrtAppBridge
@testable import CrtCore

final class MoviePixelTests: XCTestCase {
    // The movie path filters in texture memory, including on a partial
    // last row of blocks. The old path filtered tightly packed pixels.
    func testPaddedMoviePixelsEqualPackedPixels() throws {
        let dylib = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Vendor/ntscrs-capi/ntscrs_capi.dylib")
        guard FileManager.default.fileExists(atPath: dylib.path) else {
            throw XCTSkip("ntsc-rs is not built (scripts/build-ntscrs.sh)")
        }
        if !NTSCFilter.isLibraryLoaded() { try NTSCFilter.loadLibrary(dylib.path) }
        let packedStage = try XCTUnwrap(NtscStage())
        let paddedStage = try XCTUnwrap(NtscStage())
        let packedCodec = DigitalStage(), paddedCodec = DigitalStage()
        let (w, h) = (318, 179)
        let tight = w * 4, padded = (tight + 255) & ~255
        for i in 0..<6 {
            var source = (0..<(tight * h)).map { UInt8(truncatingIfNeeded: $0 * 13 + i * 53) }
            var movie = [UInt8](repeating: 0xa5, count: padded * h)
            for y in 0..<h {
                movie.replaceSubrange(y*padded..<(y*padded+tight), with: source[y*tight..<(y*tight+tight)])
            }
            func filter(_ pixels: inout [UInt8], _ stride: Int, _ stage: NtscStage, _ codec: DigitalStage) throws {
                try pixels.withUnsafeMutableBytes { bytes in
                    if i >= 2 {
                        let frame = DigitalFrameInput(frameIndex: i-2, captureSize: (128, 72), sourceFPS: 30,
                                                      settings: DigitalSettings(values: [:]))
                        codec.prefilter(frame)(bytes.baseAddress!, w, h, stride)
                    }
                    if i != 3 {
                        try stage.processPixels(bytes.baseAddress!, width: w, height: h, rowBytes: stride, frameIndex: i + 1)
                    }
                }
            }
            try filter(&source, tight, packedStage, packedCodec)
            try filter(&movie, padded, paddedStage, paddedCodec)
            for y in 0..<h {
                XCTAssertTrue(movie[y*padded..<(y*padded+tight)].elementsEqual(source[y*tight..<(y*tight+tight)]),
                              "frame \(i), row \(y)")
            }
        }
    }
}
