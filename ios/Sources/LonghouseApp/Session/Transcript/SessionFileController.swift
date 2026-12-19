import QuickLook
import UIKit
import WebKit

/// Files stay out of the transcript's JavaScript heap. Each presentation owns
/// its download and a private temporary directory, including the share sheet.
@MainActor
final class SessionFileController: UIViewController, QLPreviewControllerDataSource, WKNavigationDelegate {
    private var download: Task<Void, Never>?
    private var file: URL?
    private var initialNavigation = true
    private let status = UILabel()

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        navigationItem.leftBarButtonItem = UIBarButtonItem(
            barButtonSystemItem: .done, target: self, action: #selector(closeFile)
        )
        status.textAlignment = .center
        status.numberOfLines = 0
        status.text = "Loading from the session machine…"
        fill(status)
    }

    private func fill(_ child: UIView) {
        child.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(child)
        let area = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            child.topAnchor.constraint(equalTo: area.topAnchor),
            child.bottomAnchor.constraint(equalTo: area.bottomAnchor),
            child.leadingAnchor.constraint(equalTo: area.leadingAnchor),
            child.trailingAnchor.constraint(equalTo: area.trailingAnchor)
        ])
    }

    @objc private func closeFile() {
        dismiss(animated: true)
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        if isBeingDismissed || navigationController?.isBeingDismissed == true || view.window == nil && presentedViewController == nil {
            download?.cancel()
            if let file { try? FileManager.default.removeItem(at: file.deletingLastPathComponent()) }
        }
    }

    func load(base: URL, session: String, path: String, lines: String?) {
        let name = (path as NSString).lastPathComponent
        guard !name.isEmpty, name != ".", name != "..", name != "/" else { return }
        title = name
        var request = URLRequest(url: base.appendingPathComponent("api/timeline/sessions/\(session)/preview-file"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try? JSONEncoder().encode(["path": path])
        if let authorization = SharedAuthStore.authorizationHeader(for: base.absoluteString) {
            request.setValue(authorization, forHTTPHeaderField: "Authorization")
        }
        download = Task { [weak self] in
            do {
                let (temp, response) = try await URLSession.shared.download(for: request)
                var moved = false
                defer {
                    if !moved { try? FileManager.default.removeItem(at: temp) }
                }
                try Task.checkCancellation()
                guard let self else { return }
                let statusCode = (response as? HTTPURLResponse)?.statusCode ?? 0
                if statusCode != 200 {
                    let serverMessage = (try? Data(contentsOf: temp)).flatMap { data -> String? in
                        guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
                        if let detail = json["detail"] as? [String: Any],
                           let message = detail["message"] as? String,
                           !message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            return message
                        }
                        if let detail = json["detail"] as? String,
                           !detail.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            return detail
                        }
                        return nil
                    }
                    self.status.text = serverMessage ?? "File unavailable (HTTP \(statusCode))."
                    return
                }
                let size = try temp.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? -1
                guard response.mimeType == "application/octet-stream",
                      (0...268435456).contains(size),
                      response.expectedContentLength < 0 || Int64(size) == response.expectedContentLength
                else {
                    self.status.text = "Download was interrupted before the full file arrived. Try again."
                    return
                }
                let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
                try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
                let url = dir.appendingPathComponent(name)
                try FileManager.default.moveItem(at: temp, to: url)
                moved = true
                self.file = url
                self.display(url, size: size, lines: lines)
            } catch is CancellationError {
                return
            } catch let error as URLError where error.code == .cancelled {
                return
            } catch let error as URLError where error.code == .networkConnectionLost {
                self?.status.text = "Download was interrupted before the full file arrived. Try again."
            } catch {
                self?.status.text = "Couldn’t reach the server to load this file. Check your connection and try again."
            }
        }
    }

    @objc private func share() {
        guard let file else { return }
        let sheet = UIActivityViewController(activityItems: [file], applicationActivities: nil)
        sheet.popoverPresentationController?.barButtonItem = navigationItem.rightBarButtonItem
        present(sheet, animated: true)
    }

    private func display(_ url: URL, size: Int, lines: String?) {
        navigationItem.rightBarButtonItem = UIBarButtonItem(
            barButtonSystemItem: .action, target: self, action: #selector(share)
        )
        status.text = "Use Share to save this file or open it in another app."
        let html = ["html", "htm"].contains(url.pathExtension.lowercased())
        if size <= 4194304, html || lines != nil, let text = try? String(contentsOf: url, encoding: .utf8) {
            if let lines, let first = lines.split(separator: "-").first.flatMap({ Int($0) }), first > 0 {
                let reader = UITextView()
                reader.isEditable = false
                reader.font = .monospacedSystemFont(ofSize: 14, weight: .regular)
                reader.text = text
                fill(reader)
                let source = text as NSString
                var start = 0
                var number = 1
                while number < first && start < source.length {
                    start = NSMaxRange(source.lineRange(for: NSRange(location: start, length: 0)))
                    number += 1
                }
                if start < source.length {
                    let range = source.lineRange(for: NSRange(location: start, length: 0))
                    reader.textStorage.addAttribute(.backgroundColor, value: UIColor.systemYellow.withAlphaComponent(0.4), range: range)
                    view.layoutIfNeeded()
                    reader.scrollRangeToVisible(range)
                }
                return
            }
            if html {
                let config = WKWebViewConfiguration()
                config.websiteDataStore = .nonPersistent()
                let browser = WKWebView(frame: .zero, configuration: config)
                browser.navigationDelegate = self
                fill(browser)
                let policy = """
                <meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; form-action 'none'; base-uri 'none'">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                """
                browser.loadHTMLString(policy + text, baseURL: nil)
                return
            }
        }
        guard !html, QLPreviewController.canPreview(url as NSURL) else { return }
        let quickLook = QLPreviewController()
        quickLook.dataSource = self
        addChild(quickLook)
        fill(quickLook.view)
        quickLook.didMove(toParent: self)
    }

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        let allowed = initialNavigation && action.navigationType == .other && action.targetFrame?.isMainFrame == true
        initialNavigation = false
        decisionHandler(allowed ? .allow : .cancel)
    }

    func numberOfPreviewItems(in controller: QLPreviewController) -> Int { file == nil ? 0 : 1 }

    func previewController(_ controller: QLPreviewController, previewItemAt index: Int) -> QLPreviewItem {
        file! as NSURL
    }
}
