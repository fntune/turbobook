# Turbobook for the Mac App Store

The Store build uses the macOS App Sandbox and bundles Python. The direct download uses the user's Python environment. The two builds use different signing and packaging procedures. Use [the direct distribution script](../../scripts/bundle-mac.sh) for a GitHub release.

## Build a local archive

Use an Apple Silicon Mac with Xcode, an Apple Development identity, [XcodeGen](https://github.com/yonaskolb/XcodeGen), librsvg, and the repository Rust toolchain. Choose the Apple team and the next unused build number. From the repository root, run the following command in a shell with those values set.

```sh
APPLE_TEAM_ID="${APPLE_TEAM_ID:?Set the signing team}" \
STORE_BUILD_NUMBER="${STORE_BUILD_NUMBER:?Set a positive build number}" \
  ./scripts/archive-mac-store.sh
```

The script creates `desktop/target/store/Turbobook-<build>.xcarchive`. Set `OUTPUT_DIR` to use another folder. Existing archives are preserved. The script builds both local release targets with the `mac-app-store` feature, which selects the bundled interpreter and private runtime directory. Rebuild the direct release targets before distributing a direct download. The archive script does not upload or change the installed app.

The [Xcode project template](project.yml) signs the Python interpreter and the session server. Both helpers inherit the parent sandbox. See [Apple's helper tool guidance](https://developer.apple.com/documentation/xcode/embedding-a-helper-tool-in-a-sandboxed-app). The app requests outgoing connections and access to files the user selects. The standard library supports local Python cells without an additional Python installation. Packages such as pandas and Matplotlib are not bundled. Confirm each optional remote service and agent inside the sandbox before advertising it.

The script checks the SHA-256 hashes of the CPython 3.13.15 archive and the supplementary zlib-ng license. It includes the [standalone Python distribution](https://github.com/astral-sh/python-build-standalone/releases/tag/20260924) notices in the app resources. Verify all third-party notices for the exact build before submission.

## Verify the archive

1. Check the bundle ID, marketing version, build number and signing team in Xcode Organizer. The archive script checks the app signature and reads the entitlements from the signed app and both helpers.
2. Open a copy of [the example](../../examples/demo.tb) outside the app container. Give access to the file alone. In the Kernel menu, select **Run All Cells**. Save with Command-S. Quit and reopen the file. Check for a 13 ms median and the two slow requests at 42 ms and 90 ms.
3. Repeat the test with a Jupyter notebook. Check that the original folder contains only the intended files. Test a read-only destination and verify that a failed save prevents execution.
4. Test with a longer account name. macOS limits the size of a Unix socket address. The client and server use a shorter socket name when the full name will not fit. The session registry retains the complete identifier.
5. Verify the exported distribution build on a clean Mac through TestFlight. Repeat these checks after an upgrade. A development signature alone does not establish that the Store can distribute a build.

## Submit

The [export script](../../scripts/export-mac-store.sh) verifies the archive team, bundle ID, app signature, sandbox inheritance, and privacy manifest. It uses the current Xcode account. The default command attempts a local distribution export. It cannot upload the build or request new signing assets.

```sh
export APPLE_TEAM_ID="${APPLE_TEAM_ID:?Set the signing team}"
./scripts/export-mac-store.sh "${ARCHIVE:?Set the archive path}"
```

The optional `--upload` argument sends the build to App Store Connect. It allows Xcode to update provisioning and keeps the build eligible for App Review. Use it only after checking the app record, distribution permissions, build number, and the app contents. This step does not submit a version for review. Each attempt writes to a separate directory beside the archive.

- Register the explicit identifier `com.fntune.turbobook` for the correct team. [Create the macOS record](https://developer.apple.com/help/app-store-connect/create-an-app-record/add-a-new-app/) before upload.
- In Xcode Organizer, select the archive, **Distribute App**, and **App Store Connect**. Use an account with distribution access. Verify the Mac App Distribution and Mac Installer Distribution signatures and the provisioning profile. Do not select a TestFlight-only build if you plan to use the same build for App Review.
- After Apple processes the upload, check export compliance, the TestFlight build status, and the tester group. Confirm an installation before attaching the build to the Store version.
- Review [the listing draft](Listing.md), the app privacy responses, privacy manifest, age rating, content rights, pricing, territories, and review contact. Check support and privacy links from a signed-out browser. Confirm the [App Review Guidelines](https://developer.apple.com/app-store/review/guidelines/) for code execution and sandboxed Mac apps. The review notes must describe how users inspect and run Python source.
- Select manual release to keep publication separate from review. Record the build number, submission ID, and status returned by Apple. An upload receipt confirms delivery only.

## Privacy and file access

The Store script removes the PostHog build settings for the app and helpers. It leaves the direct release analytics policy unchanged. Audit optional data transfers and [the privacy manifest](PrivacyInfo.xcprivacy) before completing App Store Connect declarations.

The saved notebook is the source of live code. The server stops if saving fails. If the sandbox permits the notebook but denies a temporary file beside it, the server uses [Foundation's atomic write option](https://developer.apple.com/documentation/foundation/nsdata/writingoptions/atomic). This allows macOS to choose a replacement location without requesting access to the entire folder.
