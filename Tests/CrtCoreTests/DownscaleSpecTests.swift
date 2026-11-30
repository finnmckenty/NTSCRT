import XCTest
@testable import CrtCore

/// Look files are hand-editable, so a loaded width must land in the
/// Downscale panel's range: 0 or a negative width can't make a texture.
final class DownscaleSpecTests: XCTestCase {

    func testWidthsOutsideThePanelRangeClamp() {
        XCTAssertEqual(DownscaleSpec.clampedWidth(0), 16)
        XCTAssertEqual(DownscaleSpec.clampedWidth(-640), 16)
        XCTAssertEqual(DownscaleSpec.clampedWidth(1_000_000), 4096)
    }

    func testWidthsInsideTheRangePassThrough() {
        XCTAssertEqual(DownscaleSpec.clampedWidth(16), 16)
        XCTAssertEqual(DownscaleSpec.clampedWidth(640), 640)
        XCTAssertEqual(DownscaleSpec.clampedWidth(4096), 4096)
    }
}
