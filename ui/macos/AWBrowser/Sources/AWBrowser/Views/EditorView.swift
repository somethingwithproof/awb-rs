// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

import SwiftUI

struct EditorView: View {
    private static let defaultSummary = "AWB-RS automated edit"

    let pageTitle: String
    @EnvironmentObject var sessionViewModel: SessionViewModel
    /// The page whose text is shown, or nil while there is none.
    @State private var page: PageInfo?
    @State private var errorMessage: String?
    @State private var originalText = ""
    @State private var modifiedText = ""
    @State private var editSummary = EditorView.defaultSummary
    /// The summary that the rules wrote. It describes this text only.
    @State private var ruleSummary: String?
    @State private var isLoading = false
    @State private var reloadCount = 0
    @State private var diffHtml = ""

    var body: some View {
        VStack(spacing: 0) {
            // Header with page title
            HStack {
                Image(systemName: "doc.text.fill")
                    .foregroundColor(.blue)
                Text(pageTitle)
                    .font(.headline)
                Spacer()
                if isLoading {
                    ProgressView()
                        .scaleEffect(0.7)
                }
            }
            .padding()
            .background(Color(.windowBackgroundColor))

            Divider()

            // Split view: Original | Modified
            HSplitView {
                // Original text
                VStack(alignment: .leading, spacing: 8) {
                    Text("Original")
                        .font(.subheadline)
                        .fontWeight(.semibold)
                        .padding(.horizontal)
                        .padding(.top, 8)

                    ScrollView {
                        TextEditor(text: .constant(originalText))
                            .font(.system(.body, design: .monospaced))
                            .disabled(true)
                            .opacity(0.8)
                    }
                }

                // Modified text with diff highlighting
                VStack(alignment: .leading, spacing: 8) {
                    Text("Modified")
                        .font(.subheadline)
                        .fontWeight(.semibold)
                        .padding(.horizontal)
                        .padding(.top, 8)

                    ScrollView {
                        if !diffHtml.isEmpty {
                            // In a real implementation, render HTML diff
                            // For now, show modified text
                            TextEditor(text: $modifiedText)
                                .font(.system(.body, design: .monospaced))
                        } else {
                            TextEditor(text: $modifiedText)
                                .font(.system(.body, design: .monospaced))
                        }
                    }
                    // A reply from the wiki replaces this text.
                    .disabled(isLoading)
                }
            }

            Divider()

            // Controls
            VStack(spacing: 12) {
                HStack {
                    Text("Edit Summary:")
                        .font(.subheadline)
                    TextField("Edit summary", text: $editSummary)
                        .textFieldStyle(.roundedBorder)
                }

                HStack {
                    Button("Skip") {
                        skipPage()
                    }

                    Button("Revert") {
                        modifiedText = originalText
                        resetRuleSummary()
                    }
                    .disabled(isLoading || modifiedText == originalText)

                    Spacer()

                    if page == nil {
                        Button("Reload") {
                            reloadCount += 1
                        }
                        .disabled(isLoading)
                    }

                    Button("Open in Browser") {
                        openInBrowser()
                    }

                    Button("Apply Rules") {
                        applyRules()
                    }
                    .disabled(originalText.isEmpty || isLoading || RuleSet(sessionViewModel.rules).rules.isEmpty)

                    Button("Save") {
                        savePage()
                    }
                    .buttonStyle(.borderedProminent)
                    // Without the old text, a save would replace the whole page.
                    .disabled(originalText.isEmpty || isLoading || modifiedText.isEmpty || modifiedText == originalText || editSummary.isEmpty)
                    .keyboardShortcut(.return, modifiers: .command)
                }
            }
            .padding()
            .background(Color(.windowBackgroundColor))
        }
        .task(id: [pageTitle, String(reloadCount)]) {
            await loadPage()
        }
        .alert(
            "Error",
            isPresented: Binding(get: { errorMessage != nil }, set: { if !$0 { errorMessage = nil } })
        ) {
            Button("OK") {}
        } message: {
            Text(errorMessage ?? "")
        }
    }

    private func loadPage() async {
        guard !Task.isCancelled else { return }
        isLoading = true
        // The text of the last page must not be saved under this title.
        page = nil
        originalText = ""
        modifiedText = ""
        diffHtml = ""
        resetRuleSummary()
        do {
            let pageInfo = try await sessionViewModel.getPage(title: pageTitle)
            guard !Task.isCancelled else { return }
            page = pageInfo
            originalText = pageInfo.wikitext
            modifiedText = pageInfo.wikitext
        } catch {
            guard !Task.isCancelled else { return }
            errorMessage = "The page could not be loaded: \(errorText(error))"
        }
        isLoading = false
    }

    private func resetRuleSummary() {
        if editSummary == ruleSummary { editSummary = Self.defaultSummary }
        ruleSummary = nil
    }

    private func applyRules() {
        guard !originalText.isEmpty, !isLoading else { return }
        let (text, revision) = (modifiedText, page?.revision)
        isLoading = true
        Task {
            do {
                let result = try await sessionViewModel.applyRules(content: text)
                guard page?.revision == revision, modifiedText == text else {
                    isLoading = false
                    return
                }
                if result.warnings.contains("ProtectedText") {
                    errorMessage = "The rules were not applied. A rule would change text that is protected, such as a template or a comment."
                } else if result.rulesApplied.isEmpty {
                    errorMessage = "No rule matched this page."
                } else {
                    modifiedText = result.newWikitext
                    // Keep a summary that the user wrote.
                    if editSummary == Self.defaultSummary || editSummary == ruleSummary {
                        editSummary = result.summary
                        ruleSummary = result.summary
                    }
                    diffHtml = result.diffHtml
                }
            } catch {
                errorMessage = "The rules were not applied: \(errorText(error))"
            }
            isLoading = false
        }
    }

    private func savePage() {
        guard let page, !isLoading else { return }
        let (listedTitle, text, summary) = (pageTitle, modifiedText, editSummary)
        isLoading = true
        Task {
            do {
                try await sessionViewModel.savePage(
                    page,
                    content: text,
                    summary: summary
                )
                sessionViewModel.markPageAsProcessed(listedTitle)
                // The next save must start from the text that is on the wiki now.
                if self.page?.revision == page.revision {
                    // Loading it also turns off isLoading.
                    reloadCount += 1
                    return
                }
            } catch {
                errorMessage = "The wiki did not confirm the save of \"\(listedTitle)\": \(errorText(error))\n\nCheck the page history before you save again."
            }
            isLoading = false
        }
    }

    private func skipPage() {
        sessionViewModel.markPageAsProcessed(pageTitle)
        // Move to next page
    }

    private func openInBrowser() {
        if let url = sessionViewModel.pageURL(title: pageTitle) {
            NSWorkspace.shared.open(url)
        }
    }
}

