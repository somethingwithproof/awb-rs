// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

/// The page lists that `fetch_list` in `crates/awb_ffi/src/lib.rs` can load.
/// The raw values are the names it accepts.
enum ListSource: String, CaseIterable, Identifiable {
    case category
    case search
    case backlinks

    var id: Self { self }

    var label: String {
        switch self {
        case .category: "Category"
        case .search: "Search"
        case .backlinks: "Links Here"
        }
    }

    var prompt: String {
        switch self {
        case .category: "Category name"
        case .search: "Search words"
        case .backlinks: "Page title"
        }
    }
}
