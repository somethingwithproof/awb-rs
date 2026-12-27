// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

/// The message to show for an error.
func errorText(_ error: Error) -> String {
    (error as? FfiError)?.text ?? (error as? SessionError)?.text ?? error.localizedDescription
}

extension FfiError {
    /// The library's message. The generated `errorDescription` prints the Swift case name.
    var text: String {
        switch self {
        case .NetworkError(let message), .AuthenticationError(let message), .NotFound(let message),
            .PermissionDenied(let message), .ParseError(let message), .SessionNotFound(let message),
            .LockPoisoned(let message), .EngineError(let message):
            message
        }
    }
}
