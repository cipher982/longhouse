import QuickLook
import UIKit
import WebKit

/// Files stay out of the transcript's JavaScript heap. Each presentation owns
/// its download and a private temporary directory, including the share sheet.
@MainActor
final class SessionFileController: UIViewController, QLPreviewControllerDataSource, WKNavigationDelegate {
    private var downloadTask: URLSessionDownloadTask?
    private var progressObservation: NSKeyValueObservation?
    private var file: URL?
    private var closed = false
    private var initialNavigation = true
    private let status = UILabel()
    private let progressView = UIProgressView(progressViewStyle: .default)
    private let loadingStack = UIStackView()
    private var lastProgressUpdate: CFAbsoluteTime = 0

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        navigationItem.leftBarButtonItem = UIBarButtonItem(
            barButtonSystemItem: .done, target: self, action: #selector(closeFile)
        )
        status.textAlignment = .center
        status.numberOfLines = 0
        status.text = "Loading from the session machine…"
        progressView.isHidden = true
        loadingStack.axis = .vertical
        loadingStack.spacing = 12
        loadingStack.alignment = .fill
        loadingStack.addArrangedSubview(status)
        loadingStack.addArrangedSubview(progressView)
        loadingStack.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(loadingStack)
        let area = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            loadingStack.centerYAnchor.constraint(equalTo: area.centerYAnchor),
            loadingStack.leadingAnchor.constraint(equalTo: area.leadingAnchor, constant: 24),
            loadingStack.trailingAnchor.constraint(equalTo: area.trailingAnchor, constant: -24)
        ])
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

    private func cancelDownload() {
        progressObservation?.invalidate()
        progressObservation = nil
        downloadTask?.cancel()
        downloadTask = nil
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        if isBeingDismissed || navigationController?.isBeingDismissed == true || view.window == nil && presentedViewController == nil {
            closed = true
            cancelDownload()
            if let file {
                try? FileManager.default.removeItem(at: file.deletingLastPathComponent())
                self.file = nil
            }
        }
    }

    func load(base: URL, session: String, path: String, lines: String?) {
        let name = (path as NSString).lastPathComponent
        guard !name.isEmpty, name != ".", name != "..", name != "/" else { return }
        title = name
        closed = false
        cancelDownload()
        lastProgressUpdate = 0
        progressView.progress = 0
        progressView.isHidden = false
        status.text = "Loading from the session machine…"

        var request = URLRequest(url: base.appendingPathComponent("api/timeline/sessions/\(session)/preview-file"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try? JSONEncoder().encode(["path": path])
        if let authorization = SharedAuthStore.authorizationHeader(for: base.absoluteString) {
            request.setValue(authorization, forHTTPHeaderField: "Authorization")
        }

        let task = URLSession.shared.downloadTask(with: request) { [weak self] location, response, error in
            let movedResult = Self.processDownloadResult(
                location: location,
                response: response,
                error: error,
                fileName: name
            )
            DispatchQueue.main.async {
                guard let self else {
                    if case .success(let (url, _)) = movedResult {
                        try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
                    }
                    return
                }
                self.handleDownloadResult(movedResult, lines: lines)
            }
        }
        downloadTask = task
        progressObservation = task.progress.observe(\.completedUnitCount, options: [.new]) { [weak self] progress, _ in
            let written = progress.completedUnitCount
            let expected = progress.totalUnitCount
            DispatchQueue.main.async {
                self?.updateProgress(written: written, expected: expected)
            }
        }
        task.resume()
    }

    private func updateProgress(written: Int64, expected: Int64) {
        guard !closed else { return }
        let now = CFAbsoluteTimeGetCurrent()
        let finished = expected > 0 && written >= expected
        if !finished && lastProgressUpdate != 0 && now - lastProgressUpdate < 0.08 {
            return
        }
        lastProgressUpdate = now
        if expected > 0 {
            progressView.isHidden = false
            progressView.setProgress(min(1, Float(written) / Float(expected)), animated: false)
            status.text = "Loading \(Self.formatBytes(written)) of \(Self.formatBytes(expected))…"
        } else {
            progressView.isHidden = true
            status.text = "Loading \(Self.formatBytes(written))…"
        }
    }

    private func handleDownloadResult(_ result: Result<(URL, Int), DownloadFailure>, lines: String?) {
        progressObservation?.invalidate()
        progressObservation = nil
        downloadTask = nil
        progressView.isHidden = true
        switch result {
        case .success(let (url, size)):
            if closed {
                try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
                return
            }
            file = url
            display(url, size: size, lines: lines)
        case .failure(let failure):
            switch failure {
            case .cancelled:
                return
            case .message(let text):
                status.text = text
            }
        }
    }

    nonisolated private static func processDownloadResult(
        location: URL?,
        response: URLResponse?,
        error: Error?,
        fileName: String
    ) -> Result<(URL, Int), DownloadFailure> {
        if let error {
            if let location { try? FileManager.default.removeItem(at: location) }
            if let urlError = error as? URLError {
                if urlError.code == .cancelled {
                    return .failure(.cancelled)
                }
                if urlError.code == .networkConnectionLost {
                    return .failure(.message("Download was interrupted before the full file arrived. Try again."))
                }
            }
            return .failure(.message("Couldn’t reach the server to load this file. Check your connection and try again."))
        }
        guard let location else {
            return .failure(.message("Couldn’t reach the server to load this file. Check your connection and try again."))
        }
        var moved = false
        defer {
            if !moved { try? FileManager.default.removeItem(at: location) }
        }
        let statusCode = (response as? HTTPURLResponse)?.statusCode ?? 0
        if statusCode != 200 {
            let serverMessage = (try? Data(contentsOf: location)).flatMap { data -> String? in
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
            return .failure(.message(serverMessage ?? "File unavailable (HTTP \(statusCode))."))
        }
        do {
            let size = try location.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? -1
            guard let response,
                  response.mimeType == "application/octet-stream",
                  (0...268435456).contains(size),
                  response.expectedContentLength < 0 || Int64(size) == response.expectedContentLength
            else {
                return .failure(.message("Download was interrupted before the full file arrived. Try again."))
            }
            let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
            let url = dir.appendingPathComponent(fileName)
            try FileManager.default.moveItem(at: location, to: url)
            moved = true
            return .success((url, size))
        } catch {
            return .failure(.message("Couldn’t save this file for preview. Try again."))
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
                loadingStack.isHidden = true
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
                loadingStack.isHidden = true
                let config = WKWebViewConfiguration()
                config.websiteDataStore = .nonPersistent()
                let browser = WKWebView(frame: .zero, configuration: config)
                browser.navigationDelegate = self
                fill(browser)
                let policy = """
                <meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; form-action 'none'; base-uri 'none'">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                """
                browser.loadHTMLString(Self.injectAfterDoctype(html: text, snippet: policy), baseURL: nil)
                return
            }
        }
        guard !html, QLPreviewController.canPreview(url as NSURL) else { return }
        loadingStack.isHidden = true
        let quickLook = QLPreviewController()
        quickLook.dataSource = self
        addChild(quickLook)
        fill(quickLook.view)
        quickLook.didMove(toParent: self)
    }

    static func injectAfterDoctype(html: String, snippet: String) -> String {
        let range = NSRange(html.startIndex..<html.endIndex, in: html)
        // Match only ASCII HTML whitespace so U+00A0/U+3000 before doctype still
        // fall back to prepending CSP instead of landing inside <body>.
        if let regex = try? NSRegularExpression(pattern: "^\u{FEFF}?[\\t\\n\\f\\r ]*<!doctype\\b[^>]*>", options: [.caseInsensitive]),
           let match = regex.firstMatch(in: html, range: range),
           let swiftRange = Range(match.range, in: html) {
            return String(html[..<swiftRange.upperBound]) + snippet + String(html[swiftRange.upperBound...])
        }
        return snippet + html
    }

    private static func formatBytes(_ bytes: Int64) -> String {
        if bytes < 1024 { return "\(bytes) B" }
        if bytes < 1048576 { return "\(Int(ceil(Double(bytes) / 1024.0))) KiB" }
        return String(format: "%.1f MiB", Double(bytes) / 1048576.0)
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

private enum DownloadFailure: Error, Sendable {
    case cancelled
    case message(String)
}
