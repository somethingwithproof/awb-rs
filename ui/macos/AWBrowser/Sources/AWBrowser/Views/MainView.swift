// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

import SwiftUI

struct MainView: View {
    @EnvironmentObject var sessionViewModel: SessionViewModel
    @State private var selectedPage: String?
    @State private var showRuleEditor = false

    var body: some View {
        NavigationSplitView {
            // Sidebar - Page List
            PageListSidebar(selectedPage: $selectedPage)
        } detail: {
            // Detail - Editor View
            if let page = selectedPage {
                EditorView(pageTitle: page)
            } else {
                VStack {
                    Image(systemName: "doc.text")
                        .font(.system(size: 48))
                        .foregroundColor(.secondary)
                    Text("Select a page to edit")
                        .font(.title2)
                        .foregroundColor(.secondary)
                }
            }
        }
        .navigationTitle("AWBrowser")
        .toolbar {
            ToolbarItemGroup(placement: .automatic) {
                Button(action: { showRuleEditor.toggle() }) {
                    Label("Rules", systemImage: "list.bullet.rectangle")
                }

                Button(action: { sessionViewModel.logout() }) {
                    Label("Logout", systemImage: "rectangle.portrait.and.arrow.right")
                }
                .disabled(sessionViewModel.savesRunning > 0)
            }
        }
        .sheet(isPresented: $showRuleEditor) {
            RuleEditorView(rules: $sessionViewModel.rules)
        }
    }
}

struct PageListSidebar: View {
    @EnvironmentObject var sessionViewModel: SessionViewModel
    @Binding var selectedPage: String?
    @State private var searchQuery = ""
    @State private var listSource = ListSource.category
    @State private var isLoading = false

    var body: some View {
        VStack(spacing: 0) {
            // Search/Filter controls
            VStack(spacing: 8) {
                Picker("Source", selection: $listSource) {
                    ForEach(ListSource.allCases) { source in
                        Text(source.label).tag(source)
                    }
                }
                .pickerStyle(.segmented)

                HStack {
                    TextField(listSource.prompt, text: $searchQuery)
                        .textFieldStyle(.roundedBorder)

                    Button("Load") {
                        loadList()
                    }
                    .disabled(searchQuery.isEmpty || isLoading)
                }

                if let error = sessionViewModel.listError {
                    Text(sessionViewModel.pageList.isEmpty ? error : "\(error)\nThe previous list is still shown.")
                        .font(.caption)
                        .foregroundColor(.red)
                        .textSelection(.enabled)
                } else if sessionViewModel.listIsEmpty {
                    Text("No pages found")
                        .font(.caption)
                        .foregroundColor(.secondary)
                }
            }
            .padding()

            Divider()

            // Page list
            List(sessionViewModel.pageList, id: \.self, selection: $selectedPage) { page in
                HStack {
                    Image(systemName: "doc.text")
                        .foregroundColor(.blue)
                    Text(page)
                    Spacer()
                    if sessionViewModel.processedPages.contains(page) {
                        Image(systemName: "checkmark.circle.fill")
                            .foregroundColor(.green)
                    }
                }
            }

            // Stats footer
            VStack(spacing: 4) {
                Divider()
                HStack {
                    Text("Total: \(sessionViewModel.pageList.count)")
                    Spacer()
                    Text("Processed: \(sessionViewModel.processedPages.count)")
                    Spacer()
                    Text("Saved: \(sessionViewModel.savedCount)")
                }
                .font(.caption)
                .foregroundColor(.secondary)
                .padding(.horizontal)
                .padding(.vertical, 8)
            }
        }
        .frame(minWidth: 250)
    }

    private func loadList() {
        isLoading = true
        Task {
            await sessionViewModel.fetchList(source: listSource, query: searchQuery)
            isLoading = false
        }
    }
}

