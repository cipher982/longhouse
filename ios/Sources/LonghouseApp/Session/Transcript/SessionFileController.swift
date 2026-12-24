import QuickLook
import UIKit
import WebKit

/// Files stay out of the transcript's JavaScript heap. Each presentation owns
/// its download and a private temporary directory, including the share sheet.
@MainActor
final class SessionFileController: UIViewController, QLPreviewControllerDataSource, WKNavigationDelegate, UITableViewDataSource, UITableViewDelegate {
    private var downloadTask: URLSessionDownloadTask?
    private var progressObservation: NSKeyValueObservation?
    private var file: URL?
    private var directoryListing: DirectoryListing?
    private var requestBase: URL?
    private var requestSession: String?
    private var requestPath: String?
    private var hasTerminalState = false
    private var closed = false
    private var initialNavigation = true
    private let status = UILabel()
    private let progressView = UIProgressView(progressViewStyle: .default)
    private let copyPathButton = UIButton(type: .system)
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
        progressView.isHidden = true
        copyPathButton.setTitle("Copy path", for: .normal)
        copyPathButton.addTarget(self, action: #selector(copyCurrentPath), for: .touchUpInside)
        if !hasTerminalState {
            status.text = "Loading from the session machine…"
            copyPathButton.isHidden = true
        }
        loadingStack.axis = .vertical
        loadingStack.spacing = 12
        loadingStack.alignment = .fill
        loadingStack.addArrangedSubview(status)
        loadingStack.addArrangedSubview(progressView)
        loadingStack.addArrangedSubview(copyPathButton)
        loadingStack.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(loadingStack)
        let area = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            loadingStack.centerYAnchor.constraint(equalTo: area.centerYAnchor),
            loadingStack.leadingAnchor.constraint(equalTo: area.leadingAnchor, constant: 24),
            loadingStack.trailingAnchor.constraint(equalTo: area.trailingAnchor, constant: -24)
        ])
    }

    @objc private func copyCurrentPath() {
        guard let requestPath else { return }
        UIPasteboard.general.string = requestPath
        copyPathButton.setTitle("Copied", for: .normal)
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
        let trimmedPath = path.count > 1 && path.hasSuffix("/") ? String(path.dropLast()) : path
        let name = (trimmedPath as NSString).lastPathComponent
        guard !name.isEmpty, name != ".", name != ".." else { return }
        requestBase = base
        requestSession = session
        requestPath = trimmedPath
        hasTerminalState = false
        title = name
        closed = false
        cancelDownload()
        lastProgressUpdate = 0
        progressView.progress = 0
        progressView.isHidden = false
        copyPathButton.isHidden = true
        copyPathButton.setTitle("Copy path", for: .normal)
        status.text = "Loading from the session machine…"

        var request = URLRequest(url: base.appendingPathComponent("api/timeline/sessions/\(session)/preview-file"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try? JSONEncoder().encode(["path": trimmedPath])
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
                    if case .success(.file(let url, _)) = movedResult {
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

    private func handleDownloadResult(_ result: Result<DownloadPayload, DownloadFailure>, lines: String?) {
        progressObservation?.invalidate()
        progressObservation = nil
        downloadTask = nil
        progressView.isHidden = true
        switch result {
        case .success(.file(let url, let size)):
            if closed {
                try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
                return
            }
            hasTerminalState = true
            file = url
            display(url, size: size, lines: lines)
        case .success(.directory(let listing)):
            if closed { return }
            hasTerminalState = true
            displayDirectory(listing)
        case .failure(let failure):
            switch failure {
            case .cancelled:
                return
            case .message(let text):
                hasTerminalState = true
                status.text = text
                copyPathButton.isHidden = requestPath == nil
            }
        }
    }

    nonisolated private static func processDownloadResult(
        location: URL?,
        response: URLResponse?,
        error: Error?,
        fileName: String
    ) -> Result<DownloadPayload, DownloadFailure> {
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
        if response?.mimeType == "application/json" {
            guard let data = try? Data(contentsOf: location),
                  let listing = try? JSONDecoder().decode(DirectoryListing.self, from: data),
                  listing.kind == "directory"
            else {
                return .failure(.message("Couldn’t read the directory listing. Try again."))
            }
            return .success(.directory(listing))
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
            return .success(.file(url, size))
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

    private func displayDirectory(_ listing: DirectoryListing) {
        directoryListing = listing
        if listing.truncated == true {
            navigationItem.prompt = "Showing first \(listing.entries.count) items"
        } else {
            navigationItem.prompt = nil
        }
        navigationItem.rightBarButtonItem = UIBarButtonItem(
            image: UIImage(systemName: "doc.on.doc"),
            style: .plain,
            target: self,
            action: #selector(copyCurrentPath)
        )
        if listing.entries.isEmpty {
            loadingStack.isHidden = false
            status.text = "This directory is empty."
            copyPathButton.isHidden = true
            return
        }
        loadingStack.isHidden = true
        let table = UITableView(frame: .zero, style: .insetGrouped)
        table.dataSource = self
        table.delegate = self
        fill(table)
    }

    func tableView(_ tableView: UITableView, numberOfRowsInSection section: Int) -> Int {
        directoryListing?.entries.count ?? 0
    }

    func tableView(_ tableView: UITableView, cellForRowAt indexPath: IndexPath) -> UITableViewCell {
        let cell = tableView.dequeueReusableCell(withIdentifier: "entry")
            ?? UITableViewCell(style: .subtitle, reuseIdentifier: "entry")
        guard let entry = directoryListing?.entries[indexPath.row] else { return cell }
        cell.textLabel?.text = entry.name
        cell.textLabel?.font = .monospacedSystemFont(ofSize: 15, weight: .regular)
        let symbol = entry.kind == "dir" ? "folder" : entry.kind == "file" ? "doc" : "questionmark.square.dashed"
        cell.imageView?.image = UIImage(systemName: symbol)
        if let reason = entry.blockedReason {
            cell.detailTextLabel?.text = "Blocked (\(reason))"
        } else if entry.kind == "dir" {
            cell.detailTextLabel?.text = "Folder"
        } else if entry.kind == "other" {
            cell.detailTextLabel?.text = "Unsupported"
        } else if let size = entry.size {
            cell.detailTextLabel?.text = Self.formatBytes(size)
        } else {
            cell.detailTextLabel?.text = nil
        }
        cell.textLabel?.textColor = entry.previewable ? .label : .secondaryLabel
        cell.detailTextLabel?.textColor = .secondaryLabel
        cell.imageView?.tintColor = entry.previewable ? .tintColor : .tertiaryLabel
        cell.accessoryType = entry.previewable ? .disclosureIndicator : .none
        cell.selectionStyle = entry.previewable ? .default : .none
        return cell
    }

    func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
        tableView.deselectRow(at: indexPath, animated: true)
        guard let listing = directoryListing,
              let base = requestBase,
              let session = requestSession
        else { return }
        let entry = listing.entries[indexPath.row]
        guard entry.previewable else { return }
        let dirBase = listing.path.hasSuffix("/") && listing.path != "/"
            ? String(listing.path.dropLast())
            : listing.path
        let childPath = dirBase == "/" ? "/\(entry.name)" : "\(dirBase)/\(entry.name)"
        let next = SessionFileController()
        next.load(base: base, session: session, path: childPath, lines: nil)
        navigationController?.pushViewController(next, animated: true)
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

private enum DownloadPayload: Sendable {
    case file(URL, Int)
    case directory(DirectoryListing)
}

private struct DirectoryListing: Decodable, Sendable {
    let kind: String
    let path: String
    let machine: String?
    let entries: [DirectoryEntry]
    let truncated: Bool?
}

private struct DirectoryEntry: Decodable, Sendable {
    let name: String
    let kind: String
    let size: Int64?
    let previewable: Bool
    let blockedReason: String?

    enum CodingKeys: String, CodingKey {
        case name
        case kind
        case size
        case previewable
        case blockedReason = "blocked_reason"
    }
}

private enum DownloadFailure: Error, Sendable {
    case cancelled
    case message(String)
}
