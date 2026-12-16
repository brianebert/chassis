// A minimal iOS shell for chassis: starts chassis inside this app's own
// process (libchassis_ios.a, built from chassis-oss by core/), then shows
// its landing page in a WKWebView once it answers. Pull down to reload,
// swipe from the edge to go back.
//
// Settings are chassis's usual environment variables. Anything already set
// (simctl passes SIMCTL_CHILD_* through) wins; otherwise the root ticket and
// relay key come from the files bundled from Config/.
import UIKit
import WebKit

@_silgen_name("chassis_ios_start") func chassis_ios_start()
@_silgen_name("chassis_ios_resumed") func chassis_ios_resumed()

// chassis's address, set once chassis is configured at launch.
var chassisBase = URL(string: "http://127.0.0.1:4929/")!

@main
class AppDelegate: UIResponder, UIApplicationDelegate {

    func application(_ application: UIApplication, didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        let fm = FileManager.default
        let dataDir = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("chassis")
        try? fm.createDirectory(at: dataDir, withIntermediateDirectories: true)
        setenv("DATA_DIR", dataDir.path, 0)
        setenv("BOTTOM_UP_LISTEN", "127.0.0.1:4929", 0)
        setenv("BOTTOM_UP_APP_ORIGINS", "1", 0)
        if getenv("BOTTOM_UP_ROOT_TICKET") == nil, let ticket = bundled("root_ticket") {
            setenv("BOTTOM_UP_ROOT_TICKET", ticket, 1)
        }
        // chassis reads the relay key from DATA_DIR; put the bundled one
        // there the first time.
        let keyFile = URL(fileURLWithPath: String(cString: getenv("DATA_DIR"))).appendingPathComponent("iroh_api_key.txt")
        if !fm.fileExists(atPath: keyFile.path), let key = bundled("iroh_api_key") {
            fm.createFile(atPath: keyFile.path, contents: Data(key.utf8), attributes: [.posixPermissions: 0o600])
        }
        chassisBase = URL(string: "http://\(String(cString: getenv("BOTTOM_UP_LISTEN")))/")!
        // chassis's output goes to DATA_DIR/chassis.log (appended, line-buffered),
        // so it can be read off the device without attaching a console.
        // Set CHASSIS_LOG_TO_STDOUT=1 to keep it on stdout instead.
        if getenv("CHASSIS_LOG_TO_STDOUT") == nil {
            let log = URL(fileURLWithPath: String(cString: getenv("DATA_DIR"))).appendingPathComponent("chassis.log").path
            if freopen(log, "a", stdout) != nil { setvbuf(stdout, nil, _IOLBF, 0) }
            if freopen(log, "a", stderr) != nil { setvbuf(stderr, nil, _IOLBF, 0) }
            print("chassis-ios: started \(Date())")
        }
        print("chassis-ios: DATA_DIR=\(String(cString: getenv("DATA_DIR")))")
        chassis_ios_start()
        return true
    }

    func application(_ application: UIApplication, configurationForConnecting connectingSceneSession: UISceneSession, options: UIScene.ConnectionOptions) -> UISceneConfiguration {
        let configuration = UISceneConfiguration(name: nil, sessionRole: connectingSceneSession.role)
        configuration.delegateClass = SceneDelegate.self
        return configuration
    }

    func bundled(_ name: String) -> String? {
        guard let url = Bundle.main.url(forResource: name, withExtension: "txt"),
              let text = try? String(contentsOf: url, encoding: .utf8) else { return nil }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}

// The window (iOS 27 requires the scene lifecycle): a WKWebView showing
// chassis once it answers.
class SceneDelegate: UIResponder, UIWindowSceneDelegate, WKNavigationDelegate {
    var window: UIWindow?
    let web = WKWebView()
    var base: URL { chassisBase }
    // Set once chassis has answered at startup; before that, coming to the
    // foreground (which also happens at launch) has nothing to check.
    var chassisStarted = false

    func scene(_ scene: UIScene, willConnectTo session: UISceneSession, options connectionOptions: UIScene.ConnectionOptions) {
        guard let windowScene = scene as? UIWindowScene else { return }
        web.allowsBackForwardNavigationGestures = true
        web.navigationDelegate = self
        let refresh = UIRefreshControl()
        refresh.addTarget(self, action: #selector(reload(_:)), for: .valueChanged)
        web.scrollView.refreshControl = refresh
        let controller = UIViewController()
        controller.view = web
        let window = UIWindow(windowScene: windowScene)
        window.rootViewController = controller
        window.makeKeyAndVisible()
        self.window = window
        web.loadHTMLString("<h2 style='font-family:system-ui;margin:3rem'>Starting chassis...</h2>", baseURL: nil)
        waitForChassis()
    }

    @objc func reload(_ sender: UIRefreshControl) {
        if web.url?.scheme == "http" { web.reload() } else { web.load(URLRequest(url: base)) }
        sender.endRefreshing()
    }

    // Polls /stats.json until chassis answers, then loads the landing page.
    func waitForChassis() {
        URLSession.shared.dataTask(with: base.appendingPathComponent("stats.json")) { _, response, _ in
            DispatchQueue.main.async {
                if (response as? HTTPURLResponse)?.statusCode == 200 {
                    print("chassis-ios: chassis is answering; loading \(self.base)")
                    self.chassisStarted = true
                    self.web.load(URLRequest(url: self.base))
                    self.reloadUntilAppsListed(tries: 24)
                    // For testing: CHASSIS_OPEN_URL opens a page once the landing page is up.
                    if let open = getenv("CHASSIS_OPEN_URL"), let url = URL(string: String(cString: open)) {
                        DispatchQueue.main.asyncAfter(deadline: .now() + 3) { self.web.load(URLRequest(url: url)) }
                    }
                } else {
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1) { self.waitForChassis() }
                }
            }
        }.resume()
    }

    // A fresh chassis serves its landing page before the root has synced,
    // so the first load lists no published apps. Reload every 5s (up to
    // `tries` times) while the landing page is showing and says so.
    func reloadUntilAppsListed(tries: Int) {
        guard tries > 0 else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) {
            guard self.web.url == self.base else { return }
            self.web.evaluateJavaScript("document.body.innerText.includes('No apps are currently published')") { result, _ in
                if (result as? Bool) == true {
                    self.web.reload()
                    self.reloadUntilAppsListed(tries: tries - 1)
                }
            }
        }
    }

    // A page that can't load would otherwise fail silently: log it, and
    // say so in the view.
    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        showLoadError(error, webView)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        showLoadError(error, webView)
    }

    func showLoadError(_ error: Error, _ webView: WKWebView) {
        let nsError = error as NSError
        if nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorCancelled { return }
        let url = (nsError.userInfo[NSURLErrorFailingURLStringErrorKey] as? String) ?? webView.url?.absoluteString ?? "?"
        print("chassis-ios: load failed \(url): \(nsError.domain) \(nsError.code) \(nsError.localizedDescription)")
        let text = "Couldn't open \(url): \(nsError.localizedDescription) (\(nsError.domain) \(nsError.code))"
            .replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
        webView.loadHTMLString("<meta name=viewport content='width=device-width'><p style='font-family:system-ui;margin:2rem'>\(text)</p><p style='font-family:system-ui;margin:2rem'>Swipe from the left edge to go back.</p>", baseURL: nil)
    }

    // iOS can take back a suspended app's listening sockets (seen after the
    // phone locked): chassis keeps syncing but its web server stops
    // answering. Coming back to the foreground, chassis reopens them; this
    // check is the backstop: if it still doesn't answer, say so instead of
    // showing pages that can't load.
    func sceneWillEnterForeground(_ scene: UIScene) {
        guard chassisStarted else { return }
        // Have chassis reopen its listening sockets, then check it answers.
        chassis_ios_resumed()
        // The page to put back if it failed to load while the sockets reopened.
        let page = web.url?.scheme == "http" ? web.url! : base
        DispatchQueue.main.asyncAfter(deadline: .now() + 1) { self.checkChassisAnswers(page: page, tries: 10, failed: false) }
    }

    // Reopening can take a few seconds (chassis retries binding once a
    // second), so check again each second, up to `tries` times, before
    // saying chassis stopped answering. If it answers after failing, reload
    // the page, which may be showing a load error from the gap.
    func checkChassisAnswers(page: URL, tries: Int, failed: Bool) {
        var request = URLRequest(url: base.appendingPathComponent("stats.json"))
        request.timeoutInterval = 2
        URLSession.shared.dataTask(with: request) { _, response, error in
            let ok = (response as? HTTPURLResponse)?.statusCode == 200
            print("chassis-ios: foreground check: chassis \(ok ? "answers" : "does not answer (\(error?.localizedDescription ?? "no response"))"), \(tries - 1) check(s) left")
            if ok {
                if failed { DispatchQueue.main.async { self.web.load(URLRequest(url: page)) } }
                return
            }
            if tries > 1 {
                DispatchQueue.main.asyncAfter(deadline: .now() + 1) { self.checkChassisAnswers(page: page, tries: tries - 1, failed: true) }
                return
            }
            DispatchQueue.main.async {
                self.web.loadHTMLString("""
                    <meta name=viewport content='width=device-width'>
                    <div style='font-family:system-ui;margin:2rem'>
                    <h3>chassis stopped answering</h3>
                    <p>iOS closed chassis's local web server while the app was in the background
                    (for example while the phone was locked). Its network sync may still be running,
                    but pages can't load.</p>
                    <p>To recover, close this app in the app switcher (swipe it up) and open it again.</p>
                    </div>
                    """, baseURL: nil)
            }
        }.resume()
    }
}
