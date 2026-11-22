import AppKit
import CryptoKit
import WebKit

private let browserAgent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36"
private func localized(_ vi: String, _ en: String) -> String {
    ProcessInfo.processInfo.environment["RUSSENGER_LANGUAGE"] == "en" ? en : vi
}

private func isMessengerHost(_ host: String) -> Bool {
    host == "facebook.com" || host.hasSuffix(".facebook.com") ||
        host == "messenger.com" || host.hasSuffix(".messenger.com")
}

private func isMessengerURL(_ url: URL) -> Bool {
    url.scheme == "https" && isMessengerHost(url.host ?? "") &&
        (url.port == nil || url.port == 443) && url.user == nil && url.password == nil
}

private func profileID(for account: String) -> UUID {
    var hash = Array(SHA256.hash(data: Data("Russenger Call:\(account)".utf8)))
    hash[6] = (hash[6] & 0x0f) | 0x80
    hash[8] = (hash[8] & 0x3f) | 0x80
    return UUID(uuid: (hash[0], hash[1], hash[2], hash[3], hash[4], hash[5], hash[6], hash[7],
                       hash[8], hash[9], hash[10], hash[11], hash[12], hash[13], hash[14], hash[15]))
}

private enum CallMode: String {
    case audio, video
    var title: String { self == .audio ? localized("Gọi thoại", "Voice call") : localized("Gọi video", "Video call") }
    var labels: String {
        self == .audio ? "voice call|audio call|gọi thoại|gọi âm thanh" : "video call|gọi video"
    }
}

@MainActor
private final class CallApp: NSObject, NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate {
    private let url: URL
    private let mode: CallMode
    private let cookies: [HTTPCookie]
    private let profile: UUID
    private let testing: Bool
    private let status = NSTextField(wrappingLabelWithString: localized("Đang mở cuộc trò chuyện…", "Opening conversation…"))
    private var launcher: NSWindow?
    private var popup: NSWindow?
    private var webView: WKWebView?
    private var timer: Timer?
    private var attempted = false
    private var evaluating = false
    private var deadline: TimeInterval = 0

    init(url: URL, mode: CallMode, cookies: [HTTPCookie], profile: UUID, testing: Bool) {
        self.url = url
        self.mode = mode
        self.cookies = cookies
        self.profile = profile
        self.testing = testing
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let config = WKWebViewConfiguration()
        if testing {
            config.websiteDataStore = .nonPersistent()
        } else if #available(macOS 14, *) {
            config.websiteDataStore = WKWebsiteDataStore(forIdentifier: profile)
        }
        config.preferences.javaScriptCanOpenWindowsAutomatically = true
        let view = makeWebView(config)
        webView = view

        let container = NSView()
        view.translatesAutoresizingMaskIntoConstraints = false
        status.translatesAutoresizingMaskIntoConstraints = false
        status.textColor = .secondaryLabelColor
        container.addSubview(status)
        container.addSubview(view)
        NSLayoutConstraint.activate([
            status.topAnchor.constraint(equalTo: container.topAnchor, constant: 10),
            status.leadingAnchor.constraint(equalTo: container.leadingAnchor, constant: 14),
            status.trailingAnchor.constraint(equalTo: container.trailingAnchor, constant: -14),
            view.topAnchor.constraint(equalTo: status.bottomAnchor, constant: 10),
            view.leadingAnchor.constraint(equalTo: container.leadingAnchor),
            view.trailingAnchor.constraint(equalTo: container.trailingAnchor),
            view.bottomAnchor.constraint(equalTo: container.bottomAnchor),
        ])
        let launcher = makeWindow(container, width: 940, height: 690)
        launcher.alphaValue = 0
        launcher.ignoresMouseEvents = true
        launcher.orderFrontRegardless()
        self.launcher = launcher
        Task { @MainActor [self] in
            if !testing, #unavailable(macOS 14) {
                let profileKey = "RussengerCallProfile"
                if UserDefaults.standard.string(forKey: profileKey) != profile.uuidString {
                    await config.websiteDataStore.removeData(ofTypes: WKWebsiteDataStore.allWebsiteDataTypes(),
                                                            modifiedSince: .distantPast)
                    UserDefaults.standard.set(profile.uuidString, forKey: profileKey)
                }
            }
            for cookie in cookies {
                await config.websiteDataStore.httpCookieStore.setCookie(cookie)
            }
            let request = URLRequest(url: url)
            if testing {
                view.loadSimulatedRequest(request, responseHTML: """
                    <button aria-label="Gọi thoại" onclick="launch(event, 'audio')">Audio</button>
                    <button aria-label="Gọi video" onclick="launch(event, 'video')">Video</button>
                    <div id="pin" role="dialog" aria-modal="true" style="position:fixed;inset:0;background:white">
                        Enter your PIN to restore your chats
                    </div>
                    <script>
                    setTimeout(() => document.querySelector("#pin").remove(), 2200);
                    function launch(event, mode) {
                        if (!document.querySelector("#pin") && mode === "\(mode.rawValue)" &&
                            navigator.userAgent === "\(browserAgent)" &&
                            event.isTrusted && navigator.userActivation.isActive) {
                            const call = window.open("", "call");
                            if (call) call.document.body.textContent = "Russenger call fixture";
                        }
                    }
                    </script>
                    """)
            } else {
                view.load(request)
            }
            deadline = ProcessInfo.processInfo.systemUptime + (testing ? 2 : 30)
            let callTimer = Timer(timeInterval: 0.35, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.tryCall() }
            }
            timer = callTimer
            RunLoop.main.add(callTimer, forMode: .common)
        }
    }

    private func makeWebView(_ config: WKWebViewConfiguration) -> WKWebView {
        let view = WKWebView(frame: .zero, configuration: config)
        view.customUserAgent = browserAgent
        view.navigationDelegate = self
        view.uiDelegate = self
        return view
    }

    private func makeWindow(_ content: NSView, width: CGFloat, height: CGFloat) -> NSWindow {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: height),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable],
                              backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.title = "Russenger – \(mode.title)"
        window.contentView = content
        window.delegate = self
        window.center()
        return window
    }

    private func showWindow(_ window: NSWindow) {
        window.alphaValue = 1
        window.ignoresMouseEvents = false
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    private func fail(_ message: String) {
        timer?.invalidate()
        if testing { exit(1) }
        if let launcher, launcher.alphaValue > 0 {
            status.stringValue = message
            return
        }
        launcher?.orderOut(nil)
        let alert = NSAlert()
        alert.messageText = localized("Không mở được cuộc gọi", "Could not open the call")
        alert.informativeText = message
        alert.addButton(withTitle: localized("Đóng", "Close"))
        NSApp.activate(ignoringOtherApps: true)
        alert.runModal()
        NSApp.terminate(nil)
    }

    private func tryCall() {
        if ProcessInfo.processInfo.systemUptime >= deadline {
            fail(attempted
                ? localized("Messenger chưa mở cửa sổ cuộc gọi. Hãy kiểm tra thông báo của Facebook trước khi thử lại.", "Messenger did not open the call window. Check Facebook before trying again.")
                : localized("Messenger chưa hiện nút gọi cho cuộc trò chuyện này.", "Messenger did not show a call button for this conversation."))
            return
        }
        guard !attempted, !evaluating, let view = webView, let current = view.url,
              isMessengerURL(current) else { return }
        if !testing, let launcher,
           current.path.hasPrefix("/login") || current.path.hasPrefix("/checkpoint") {
            deadline = ProcessInfo.processInfo.systemUptime + 30
            if launcher.alphaValue == 0 {
                status.stringValue = localized("Đăng nhập hoặc xác thực với Facebook để tiếp tục cuộc gọi.", "Sign in or verify your Facebook account to continue.")
                showWindow(launcher)
            }
            return
        }
        evaluating = true
        let thread = url.lastPathComponent
        view.evaluateJavaScript("""
            (() => {
                const path = location.pathname.replace(/\\/$/, "");
                if (!["/messages/t/\(thread)", "/messages/e2ee/t/\(thread)", "/t/\(thread)"].includes(path)) return "loading";
                const pin = [...document.querySelectorAll('[role="dialog"], [aria-modal="true"]')].some(dialog =>
                    dialog.getClientRects().length > 0 && getComputedStyle(dialog).visibility === "visible" &&
                    /enter your pin|restore your chats|nhập.*mã pin|khôi phục.*(tin nhắn|đoạn chat)/i.test(dialog.textContent));
                if (pin) {
                    window.russengerCallReadyAt = null;
                    return "pin";
                }
                const labels = /\(mode.labels)/i;
                const buttons = [...document.querySelectorAll('button, [role="button"], a[aria-label]')].filter(button => {
                    const name = button.getAttribute("aria-label") || button.title || button.getAttribute("data-tooltip-content") || "";
                    const rect = button.getBoundingClientRect();
                    return labels.test(name) && rect.width > 0 && rect.height > 0 && rect.top >= 0 && rect.top < 180 &&
                        !button.disabled && getComputedStyle(button).visibility === "visible" &&
                        !button.closest('[aria-disabled="true"], [aria-hidden="true"], [inert]');
                });
                if (buttons.length !== 1) {
                    window.russengerCallReadyAt = null;
                    return "loading";
                }
                const rect = buttons[0].getBoundingClientRect();
                const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
                if (!hit || !buttons[0].contains(hit)) {
                    window.russengerCallReadyAt = null;
                    return "blocked";
                }
                window.russengerCallReadyAt ??= performance.now();
                if (performance.now() - window.russengerCallReadyAt < 750) return "loading";
                return [rect.x + rect.width / 2, rect.y + rect.height / 2];
            })()
            """) { [weak self] result, _ in
            guard let self else { return }
            evaluating = false
            switch result as? String {
            case "pin":
                deadline = ProcessInfo.processInfo.systemUptime + (testing ? 3 : 30)
                status.stringValue = localized("Nhập PIN trong Messenger. Russenger sẽ gọi sau khi khôi phục xong.", "Enter your PIN in Messenger. Russenger will start the call after restoration.")
                if !testing, let launcher, launcher.alphaValue == 0 {
                    showWindow(launcher)
                }
            case "blocked":
                deadline = ProcessInfo.processInfo.systemUptime + (testing ? 3 : 30)
                status.stringValue = localized("Hoàn tất thông báo của Messenger để tiếp tục cuộc gọi.", "Complete the Messenger prompt to continue.")
            default:
                if let point = result as? [Double], point.count == 2,
                   popup == nil, view.url == current,
                   clickInWebView(view, x: point[0], y: point[1]) {
                    attempted = true
                    deadline = ProcessInfo.processInfo.systemUptime + (testing ? 3 : 15)
                    status.stringValue = localized("Đang chờ Messenger mở cửa sổ cuộc gọi…", "Waiting for Messenger to open the call window…")
                }
            }
        }
    }

    private func clickInWebView(_ view: WKWebView, x: CGFloat, y: CGFloat) -> Bool {
        guard let window = view.window,
              let current = view.url, isMessengerURL(current) else { return false }
        let point = NSPoint(x: x, y: view.isFlipped ? y : view.bounds.height - y)
        guard view.bounds.contains(point) else { return false }
        let location = view.convert(point, to: nil)
        let timestamp = ProcessInfo.processInfo.systemUptime
        func mouseEvent(_ type: NSEvent.EventType, pressure: Float) -> NSEvent? {
            NSEvent.mouseEvent(with: type, location: location, modifierFlags: [], timestamp: timestamp,
                               windowNumber: window.windowNumber, context: nil, eventNumber: 0,
                               clickCount: 1, pressure: pressure)
        }
        guard let down = mouseEvent(.leftMouseDown, pressure: 1),
              let up = mouseEvent(.leftMouseUp, pressure: 0) else { return false }
        if !window.isKeyWindow {
            window.ignoresMouseEvents = false
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        }
        guard window.isKeyWindow else { return false }
        // A launcher exposed for PIN entry goes back to being invisible before the call.
        window.alphaValue = 0
        window.ignoresMouseEvents = false
        NSApp.postEvent(down, atStart: false)
        NSApp.postEvent(up, atStart: false)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [weak window] in
            window?.ignoresMouseEvents = true
        }
        return true
    }

    private func allowsNavigation(_ url: URL?) -> Bool {
        guard let url else { return false }
        if url.absoluteString == "about:blank" { return true }
        return testing ? url == self.url : isMessengerURL(url)
    }

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
        let subframe = !testing && action.targetFrame?.isMainFrame == false
        let emptyPopup = webView === self.webView && action.targetFrame == nil &&
            action.request.url?.absoluteString.isEmpty != false
        decisionHandler(subframe || emptyPopup || allowsNavigation(action.request.url) ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
                 decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void) {
        decisionHandler(!response.isForMainFrame || allowsNavigation(response.response.url) ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for action: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        let source = action.sourceFrame.securityOrigin
        let allowedSource = source.protocol == "https" && isMessengerHost(source.host) &&
            (source.port == 0 || source.port == 443)
        // WebKit can represent window.open("") as a non-nil URL with an empty string.
        let empty = action.request.url?.absoluteString.isEmpty != false
        guard popup == nil, webView === self.webView, allowedSource,
              empty || allowsNavigation(action.request.url) else { return nil }
        // Use the provided configuration to preserve the popup's opener and cookies.
        let view = makeWebView(configuration)
        let window = makeWindow(view, width: 800, height: 600)
        popup = window
        showWindow(window)
        launcher?.orderOut(nil)
        timer?.invalidate()
        if testing {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
                view.evaluateJavaScript("!!window.opener && document.body.textContent === 'Russenger call fixture'") { result, _ in
                    guard self.launcher?.alphaValue == 0, self.launcher?.isVisible == false,
                          window.alphaValue == 1, window.isVisible,
                          view.customUserAgent == browserAgent, result as? Bool == true else { exit(1) }
                    print("WebKit showed only the \(self.mode.rawValue) popup and kept its opener intact.")
                    exit(0)
                }
            }
        }
        return view
    }

    func webView(_ webView: WKWebView, requestMediaCapturePermissionFor origin: WKSecurityOrigin,
                 initiatedByFrame frame: WKFrameInfo, type: WKMediaCaptureType,
                 decisionHandler: @escaping (WKPermissionDecision) -> Void) {
        let allowed = !testing && origin.protocol == "https" && isMessengerHost(origin.host) &&
            (origin.port == 0 || origin.port == 443)
        decisionHandler(allowed ? .prompt : .deny)
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        guard webView === self.webView, (error as NSError).code != NSURLErrorCancelled, !testing else { return }
        fail(localized("Không tải được cuộc trò chuyện từ Facebook. Hãy thử gọi lại.", "Could not load the Facebook conversation. Please try calling again."))
    }

    func webViewDidClose(_ webView: WKWebView) {
        if webView === popup?.contentView { NSApp.terminate(nil) }
    }

    func windowWillClose(_ notification: Notification) {
        NSApp.terminate(nil)
    }
}

@main
private enum CallMain {
    @MainActor
    static func main() {
        let args = CommandLine.arguments
        guard args.count == 3, let mode = CallMode(rawValue: args[2]) else { exit(2) }
        let testing = args[1] == "--self-test"
        let target = testing ? "https://www.facebook.com/messages/t/123" : args[1]
        guard let url = URL(string: target), url.host == "www.facebook.com", isMessengerURL(url),
              url.path.range(of: #"^/messages/t/[0-9]+/?$"#, options: .regularExpression) != nil else { exit(2) }

        let cookies = testing ? [] : String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self)
            .split(separator: ";").compactMap { part -> HTTPCookie? in
                let pair = part.trimmingCharacters(in: .whitespacesAndNewlines).split(separator: "=", maxSplits: 1)
                guard pair.count == 2 else { return nil }
                let name = String(pair[0])
                var properties: [HTTPCookiePropertyKey: Any] = [
                    .name: name, .value: String(pair[1]), .domain: ".facebook.com", .path: "/", .secure: "TRUE",
                ]
                if ["xs", "fr", "sb", "datr"].contains(name) {
                    properties[HTTPCookiePropertyKey("HttpOnly")] = "TRUE"
                }
                return HTTPCookie(properties: properties)
            }
        let account = testing ? "russenger-call-self-test" : cookies.first(where: { $0.name == "c_user" })?.value
        guard let account, testing || cookies.contains(where: { $0.name == "xs" }) else { exit(2) }
        let call = CallApp(url: url, mode: mode, cookies: cookies, profile: profileID(for: account), testing: testing)
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        app.delegate = call
        app.run()
    }
}
