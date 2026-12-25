# ios

The SwiftUI iOS app, its widget and Live Activity. Where things live:
[`ARCHITECTURE.md`](../ARCHITECTURE.md).

- `Sources/LonghouseApp/` is the app target, grouped by feature; `Sources/Shared/`
  is shared with the widget; tests in `Tests/` mirror the source folders.
- The Xcode project is generated from `XcodeHarness/project.yml` by
  `make ios-project`; the build fails early when it is stale.
- The session transcript renders in a web view. Its document,
  `Resources/Transcript/transcript.html`, is built from
  `web/src/embeds/ios-transcript/` by `make generate-ios-transcript`.
- `Sources/Shared/Generated/` is written by generators; never edit it.

Test: `make test-ios`. Previews: `make ios-previews`. Renderer benchmark:
`make benchmark-ios-transcript`. Ship: `make ios-ship`
(`make ios-status` says how far a commit got). Install on the paired iPhone for
debugging: `make phone-deploy`. Public TestFlight beta: `make testflight` (see
[`RELEASE.md`](../RELEASE.md)).
For a focused bench run, `make ios-unit TEST=LonghouseIOSTests/SessionModelsTests`
selects a suite; append `/testName` to select one case. The merge gate's schemes
and targets are in [`ios.mk`](ios.mk).
