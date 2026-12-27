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
    @Published var processedPages: Set<String> = []
    @Published var savedCount = 0

    private var sessionHandle: SessionHandle?

    func login(wikiUrl: String, username: String, password: String) async throws {
        // Call FFI to create session
        // This calls the Rust UniFFI-generated Swift bindings
        let handle = try AWBrowser.createSession(
            wikiUrl: wikiUrl,
            username: username,
            password: password
        )

        self.sessionHandle = handle

        // Attempt login
        try AWBrowser.login(handle: handle)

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
        processedPages = []
        savedCount = 0
        wikiUrl = ""
        username = ""
    }

    func fetchList(source: ListSource, query: String) async {
        guard let handle = sessionHandle else { return }
        listError = nil

        do {
            let list = try AWBrowser.fetchList(handle: handle, source: source.rawValue, query: query)
            self.pageList = list
        } catch {
            listError = (error as? FfiError)?.text ?? error.localizedDescription
        }
    }

    func getPage(title: String) async throws -> PageInfo {
        guard let handle = sessionHandle else {
            throw SessionError.notLoggedIn
        }

        return try AWBrowser.getPage(handle: handle, title: title)
    }

    func applyRules(content: String, rulesJson: String = "{\"rules\":[]}") async throws -> TransformResult {
        guard let handle = sessionHandle else {
            throw SessionError.notLoggedIn
        }

        return try AWBrowser.applyRules(handle: handle, content: content, rulesJson: rulesJson)
    }

    /// Saves the text of `page`. The wiki refuses it if the same text has changed since.
    func savePage(_ page: PageInfo, content: String, summary: String) async throws {
        guard let handle = sessionHandle else {
            throw SessionError.notLoggedIn
        }

        try AWBrowser.savePage(
            handle: handle,
            title: page.title,
            content: content,
            summary: summary,
            baseRevision: page.revision
        )
        savedCount += 1
    }

    func markPageAsProcessed(_ title: String) {
        processedPages.insert(title)
    }
}

enum SessionError: Error {
    case notLoggedIn
}
