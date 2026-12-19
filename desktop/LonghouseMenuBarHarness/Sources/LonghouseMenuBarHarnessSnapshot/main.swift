import Foundation
import LonghouseMenuBarCore

/// Renders the panel offscreen to a PNG; needs no window or GUI session.
///
/// `--input <fixture.json> --output <panel.png> [--appearance dark|light]`
/// renders one fixture. `--health-exec <cmd> [--health-arg ...]` instead runs
/// that command once and renders what the panel shows for its result, which is
/// how the "can't read this Mac" state is rendered from a failing command.
@main
struct LonghouseMenuBarHarnessSnapshot {
    @MainActor
    static func main() throws {
        let config = try AppConfig.parse(arguments: Array(CommandLine.arguments.dropFirst()))
        print(try SnapshotRenderer.renderOnce(config: config).path)
    }
}
