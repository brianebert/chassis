# chassis on iOS

A minimal iOS app that runs a chassis inside its own process and shows it in
a WKWebView. For testing chassis on iOS; not for distribution.

- `core/` - a Rust library crate that compiles chassis's own source as-is
  (`core/build-for-xcode.sh` links each file of `../src` into `core/src/`)
  and adds two C entry points in `core/src/lib.rs`: `chassis_ios_start()`,
  and `chassis_ios_resumed()`, which has chassis reopen its listening
  sockets.
- `ChassisShell/App.swift` - the app: sets chassis's environment, starts it,
  waits for `http://127.0.0.1:4929/stats.json`, then loads the landing page.
  Pull down to reload; swipe from the left edge to go back.
- `Config/` - `root_ticket.txt` and `iroh_api_key.txt`, bundled into the app
  and not committed. Make it first with `./make-config.sh`, from the values
  in `../install-chassis.sh`: the same read-only root ticket and shared
  relay key every installer ships (see the main README's "What the
  installer grants").
- `ChassisShell.xcodeproj` - its first build phase runs
  `core/build-for-xcode.sh`, which builds `libchassis_ios.a` for the
  platform being built (device or simulator), so Xcode's Run is all it takes.

## Run it on an iPhone

1. Xcode > Settings > Accounts: sign in with your Apple ID.
2. Open `ChassisShell.xcodeproj`. Target ChassisShell > Signing & Capabilities:
   Automatically manage signing, and pick your team (the project names the
   maintainer's). Change the bundle identifier if Xcode says it's taken.
3. Connect the iPhone and trust this Mac. On the phone, turn on Settings >
   Privacy & Security > Developer Mode and restart when asked.
4. Pick the iPhone as the run destination and press Run. Xcode registers the
   phone, makes a development certificate and profile, and installs the app.
   The first chassis build takes a few minutes.
5. chassis's log is `chassis.log` in the app's data container (Library/
   Application Support/chassis/), or Xcode's console when the scheme sets
   `CHASSIS_LOG_TO_STDOUT`. From the command line:
   `xcrun devicectl device copy from --device <id> --domain-type appDataContainer --domain-identifier engineering.chassis.ios-shell --source "Library/Application Support/chassis/chassis.log" --destination chassis.log`

Without the Xcode GUI: `xcodebuild -project ChassisShell.xcodeproj -scheme
ChassisShell -destination id=<device id> -derivedDataPath build/DerivedData
-allowProvisioningUpdates -allowProvisioningDeviceRegistration build`, then
`xcrun devicectl device install app --device <id>
build/DerivedData/Build/Products/Debug-iphoneos/chassis.app`.

## Run it in the Simulator

Pick an iPhone simulator in Xcode and press Run. The Simulator shares this Mac's
network, so the chassis also answers at http://127.0.0.1:4929/ in a Mac
browser - which also means port 4929 must be free on this Mac.

The wallet's sealing key is in the app's Keychain, on this phone only:
readable only while the phone is unlocked, not synced and not in backups.
A backup holds the sealed wallet but not its key, so restoring a phone
from a backup needs the wallet's recovery words.

## What it doesn't do

- iOS suspends the app soon after it leaves the foreground; chassis stops
  syncing until it's opened again. No push notifications. iOS also takes
  back chassis's listening sockets while it's suspended, so coming back to
  the foreground the app calls `chassis_ios_resumed()` and then checks that
  chassis answers, once a second for up to 10 seconds, reloading the page
  when it does; only after that does it say chassis stopped answering.
- No installer, self-update or launchd supervision; chassis turns off its
  zero-neighbor self-restart by itself.
