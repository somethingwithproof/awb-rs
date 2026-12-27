// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

import SwiftUI

@MainActor
class SessionViewModel: ObservableObject {
    @Published var isLoggedIn = false
    @Published var showLoginSheet = false
    @Published var wikiUrl = ""
    @Published var username = ""
    @Published var pageList: [String] = []
    @Published var listError: String?
    @Published var listIsEmpty = false
    @Published var rules: [RuleItem] = []
    @Published var processedPages: Set<String> = []
    @Published var savedCount = 0
    /// Signing out has to wait for these, so that their result can be shown.
    @Published var savesRunning = 0

    private var sessionHandle: SessionHandle?

    func login(wikiUrl: String, username: String, password: String) async throws {
        // Account@botname. Other names sign in with all the rights of the account.
        let parts = username.split(separator: "@", omittingEmptySubsequences: false)
        guard parts.count > 1, parts.allSatisfy({ !$0.isEmpty }) else { throw SessionError.notABotName }

        // Call FFI to create session
        // This calls the Rust UniFFI-generated Swift bindings
        let handle = try AWBrowser.createSession(
            wikiUrl: wikiUrl,
            username: username,
            password: password
        )
        do {
            try await inBackground { try AWBrowser.login(handle: handle) }
        } catch {
            try? AWBrowser.destroySession(handle: handle)
            throw error
        }
        sessionHandle = handle

        // Update state
        self.wikiUrl = wikiUrl
        self.username = username
        self.isLoggedIn = true
    }

    func logout() {
        // Destroy the session on the Rust side
        if let handle = sessionHandle {
            try? AWBrowser.destroySession(handle: handle)
        }

        isLoggedIn = false
        sessionHandle = nil
        pageList = []
        listError = nil
        listIsEmpty = false
        processedPages = []
        savedCount = 0
        wikiUrl = ""
        username = ""
    }

    func fetchList(source: ListSource, query: String) async {
        guard let handle = sessionHandle else { return }
        listError = nil
        listIsEmpty = false

        do {
            let list = try await inBackground {
                try AWBrowser.fetchList(handle: handle, source: source.rawValue, query: query)
            }
            // The user may have signed out in the meantime.
            guard sessionHandle?.id == handle.id else { return }
            pageList = list
            listIsEmpty = list.isEmpty
        } catch {
            guard sessionHandle?.id == handle.id else { return }
            listError = errorText(error)
        }
    }

    func getPage(title: String) async throws -> PageInfo {
        guard let handle = sessionHandle else {
            throw SessionError.notLoggedIn
        }

        return try await inBackground { try AWBrowser.getPage(handle: handle, title: title) }
    }

    func applyRules(content: String) async throws -> TransformResult {
        guard let handle = sessionHandle else {
            throw SessionError.notLoggedIn
        }

        let json = try RuleSet(rules).json()
        return try await inBackground {
            try AWBrowser.applyRules(handle: handle, content: content, rulesJson: json)
        }
    }

    /// Saves the text of `page`. The wiki refuses it if the same text has changed since.
    func savePage(_ page: PageInfo, listedAs listedTitle: String, content: String, summary: String) async throws {
        guard let handle = sessionHandle else {
            throw SessionError.notLoggedIn
        }

        savesRunning += 1
        defer { savesRunning -= 1 }
        try await inBackground {
            try AWBrowser.savePage(
                handle: handle,
                title: page.title,
                content: content,
                summary: summary,
                baseRevision: page.revision
            )
        }
        savedCount += 1
        markPageAsProcessed(listedTitle)
    }

    /// Runs a call to the library, which waits for the wiki, without stopping the window.
    private func inBackground<T: Sendable>(_ call: @escaping @Sendable () throws -> T) async throws -> T {
        try await Task.detached(operation: call).value
    }

    /// The address of a page on the wiki, next to the wiki's api.php.
    func pageURL(title: String) -> URL? {
        guard var parts = URLComponents(string: wikiUrl), parts.path.hasSuffix("/api.php") else { return nil }
        parts.path = parts.path.dropLast("api.php".count) + "index.php"
        parts.queryItems = [URLQueryItem(name: "title", value: title)]
        // A server reads a plain + in a query as a space.
        parts.percentEncodedQuery = parts.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
        return parts.url
    }

    func markPageAsProcessed(_ title: String) {
        processedPages.insert(title)
    }
}

enum SessionError: Error {
    case notLoggedIn
    case notABotName

    var text: String {
        switch self {
        case .notLoggedIn: "You are not signed in."
        case .notABotName: "Use a bot password. Its user name looks like Account@botname. Create one on the wiki's Special:BotPasswords page."
        }
    }
}
