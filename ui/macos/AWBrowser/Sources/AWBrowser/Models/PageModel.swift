// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

import Foundation

// Note: SessionHandle, PageInfo, and TransformResult are now defined in Generated/awb_ffi.swift
// These models are for UI-layer data structures only

struct RuleItem: Identifiable {
    let id: UUID
    var find: String
    var replace: String
    var enabled: Bool
    var isRegex: Bool
    var caseSensitive: Bool
    var comment: String

    init(id: UUID = UUID(), find: String, replace: String, enabled: Bool, isRegex: Bool, caseSensitive: Bool, comment: String) {
        self.id = id
        self.find = find
        self.replace = replace
        self.enabled = enabled
        self.isRegex = isRegex
        self.caseSensitive = caseSensitive
        self.comment = comment
    }
}

/// The JSON form of `RuleSet` in `crates/awb_domain/src/rules.rs`.
struct RuleSet: Encodable {
    struct Rule: Encodable {
        let id: UUID
        let enabled: Bool
        let order: Int
        let kind: Kind
        let comment_fragment: String?
    }

    enum Kind: Encodable {
        case Plain(find: String, replace: String, case_sensitive: Bool)
        case Regex(pattern: String, replacement: String, case_insensitive: Bool)
    }

    let rules: [Rule]

    /// Leaves out rules that are switched off or have nothing to find.
    init(_ items: [RuleItem]) {
        // Pages have no carriage returns, but pasted text can.
        func text(_ value: String) -> String { value.replacingOccurrences(of: "\r\n", with: "\n") }
        rules = items.filter { $0.enabled && !$0.find.isEmpty }.enumerated().map { order, item in
            Rule(
                id: item.id, enabled: true, order: order,
                kind: item.isRegex
                    ? .Regex(pattern: text(item.find), replacement: text(item.replace), case_insensitive: !item.caseSensitive)
                    : .Plain(find: text(item.find), replace: text(item.replace), case_sensitive: item.caseSensitive),
                comment_fragment: item.comment.isEmpty ? nil : item.comment)
        }
    }

    func json() throws -> String {
        String(decoding: try JSONEncoder().encode(self), as: UTF8.self)
    }
}
