# Chassis vs. Apple App Review Guidelines

As of 2026-10-28. Source: https://developer.apple.com/app-store/review/guidelines/

## Bottom line

Chassis breaks none of these rules today, because they only govern apps
distributed through Apple's App Stores. Chassis is installed directly, by
`install-chassis.sh` or a `.pkg`.

Developer ID distribution needs only notarization: an automated malware scan
plus signing and hardened-runtime checks. Nobody reviews the app against the
App Review Guidelines.

Submitting chassis to the Mac App Store, or shipping the iOS chassis through
the App Store, would conflict with several rules. Some of those conflicts are
fundamental.

## Fundamental conflicts

These rules conflict with how chassis is designed, so tidying the code would
not fix them.

| Chassis behaviour | Rule | Why it conflicts |
| --- | --- | --- |
| Create-app charges $1 in USDC; apps' payment widgets sell digital goods for crypto | 3.1.1 | Unlocking features or digital services must use Apple's in-app purchase. The rule names cryptocurrencies and crypto wallets as forbidden unlock methods. Other payment methods are allowed only for physical goods or services used outside the app (3.1.3(e)), or one-to-one live services (3.1.3(d)). |
| Runs as a launchd agent that starts at login and keeps running | 2.4.5(iii), Mac App Store | Login items and processes that outlive the app need the user's consent. The shell-script launchd install also breaks 2.4.5(ii). |
| `install-chassis.sh` and `.pkg` installers | 2.4.5(ii) | Mac App Store apps must be one Xcode-built bundle, with no third-party installer and nothing written to shared locations. |
| `--update` self-update, and the planned v6 `.pkg` updater | 2.4.5(vii) | Updates may come only through the Mac App Store. |
| Unsandboxed process writing to `~/Library/Application Support`, its data folder and the Keychain | 2.4.5(i), 2.5.2 | Mac App Store apps must run in the App Sandbox. A local server is allowed with the network entitlements, but the install layout would have to change. 2.5.2 also forbids running downloaded code that changes the app's features. |
| A persistent sync node and HTTP server on iOS | 2.5.4 | iOS gives background time only for listed purposes, such as VoIP or audio. The iOS sketch already assumes push-triggered wake-ups, which fits. |

## Fixable with work: apps from peers are "mini apps" (4.7)

HTML/JS apps delivered over iroh fall under 4.7. Apple allows them, but holds
the developer responsible for every app on the network.

- **Moderation (1.2, 4.7.1):** content filtering, reporting, blocking abusive
  users, and published contact details. This covers chat topics, user-made
  apps, and create-app, which counts as AI content creation. The P2P design has
  no central place to enforce any of it.
- **Anonymous chat (1.2):** random or anonymous chat apps are barred from the
  App Store. Chat would need identity or moderation first.
- **Index of apps (4.7.4):** every app on offer must be listed, with universal
  links. The landing page roughly does this already.
- **Age restriction (4.7.5):** apps above the host app's age rating must be
  flagged, and underage users kept out, based on verified or declared age.
- **Data and permissions (4.7.3):** nothing passes to an individual app without
  the user's explicit consent each time. Per-app origins and the wallet's
  per-app approval point in this direction.
- **Native capabilities (4.7.2):** native platform features can't be exposed to
  these apps without Apple's permission. The chassis wallet signing on an app's
  behalf might count.

## Small fixes worth doing anyway

- **Third-party AI (5.1.2(i)):** users must be told their data goes to a
  third-party AI, and must agree first. Create-app sends prompts to Anthropic
  through Tenki, and its page doesn't say so.
- **Privacy policy (5.1.1):** one is required.
- **Wallet (3.1.5(i)):** a crypto wallet app needs an organization developer
  account, not an individual one. This matters when enrolling for the Apple
  developer certificates.

## No conflict

- **Public APIs only (2.5.1):** Keychain, CoreWLAN and networking are all public
  APIs; the vendored patches don't change that.
- **VPN apps (5.4):** iroh relays aren't a VPN.
- **Mining (3.1.5(ii)):** chassis does none.
- **Shared relay key:** baking it into the installer breaks no listed rule.

## What it means for the roadmap

- **Mac, v6 Developer ID `.pkg`:** no exposure to review. Only notarization
  applies.
- **iOS chassis:** the App Store is the main route outside the EU, so these
  rules matter. 3.1.1 is the deal-breaker: an App Store build must switch to
  in-app purchase, sell only physical or offline goods, or drop payments. The
  4.7 moderation duties are a large job for a P2P network.

**Open question:** Apple marks a subset of rules as also applying to notarized
iOS apps distributed outside the App Store in the EU. That marker is an icon
lost in the text conversion, so this note doesn't yet sort which rules carry it.
