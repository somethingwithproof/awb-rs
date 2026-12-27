// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

//! Masking engine: protects regions of wikitext that must not be transformed.
//!
//! The mask→transform→unmask pattern ensures that comments, templates, links to files
//! and the text in some tags are never altered by general fixes or find-and-replace
//! rules. `mask` lists them.
//!
//! Guarantees:
//! - The time to mask a text grows with its length, also if nothing in it is closed.
//! - Sentinels are guaranteed absent from the original text.
//! - Exact byte restoration on unmask.
//! - If a sentinel is missing or doubled → return original text (fail closed).

use std::borrow::Cow;
use std::collections::HashMap;

/// Each region is replaced with one character from a private-use plane: the first
/// region with `FIRST`, the next with the character after it, and so on. A rule that
/// looks for letters, digits or spaces cannot match them, and nothing can split them.
const FIRST: char = '\u{F0000}';
const LAST: char = '\u{FFFFD}';

fn is_sentinel(c: char) -> bool {
    (FIRST..=LAST).contains(&c)
}

fn sentinel(index: usize) -> Option<char> {
    let c = char::from_u32(FIRST as u32 + u32::try_from(index).ok()?)?;
    is_sentinel(c).then_some(c)
}

/// Holds masked regions and the masked text.
#[derive(Debug)]
pub struct MaskedText {
    /// The text with protected regions replaced by sentinels.
    pub masked: String,
    /// The original regions, in order, corresponding to sentinel indices.
    regions: Vec<String>,
    /// The text could not be masked, so it must not be changed.
    blocked: bool,
    /// The original text, kept for fail-closed restoration.
    original: String,
}

impl MaskedText {
    /// Apply a transformation function to the masked text.
    /// The function receives the masked text (with sentinels in place of protected regions)
    /// and should return the transformed text (leaving sentinels intact).
    pub fn transform<F>(&mut self, f: F)
    where
        F: FnOnce(&str) -> String,
    {
        self.masked = f(&self.masked);
    }

    /// Restore all sentinels with original content.
    /// If any sentinel is missing or extra sentinels remain, returns the original text unchanged (fail closed).
    pub fn unmask(mut self) -> String {
        let original = std::mem::take(&mut self.original);
        self.restore(&original).unwrap_or(original)
    }

    /// Like `unmask`, but returns `None` if the transformation changed protected text.
    pub fn try_unmask(mut self) -> Option<String> {
        let original = std::mem::take(&mut self.original);
        self.restore(&original)
    }

    fn restore(self, original: &str) -> Option<String> {
        if self.blocked {
            return (self.masked == original).then_some(self.masked);
        }
        let mut regions: Vec<Option<String>> = self.regions.into_iter().map(Some).collect();
        let mut result = String::with_capacity(original.len());
        for c in self.masked.chars() {
            if is_sentinel(c) {
                // Each region has to come back exactly once.
                let index = (c as u32 - FIRST as u32) as usize;
                result.push_str(&regions.get_mut(index)?.take()?);
            } else {
                result.push(c);
            }
        }
        regions.iter().all(Option::is_none).then_some(result)
    }
}

/// Mask protected regions in wikitext.
///
/// Protected regions (in scan order):
/// 1. HTML comments: `<!-- ... -->`
/// 2. The extension tags in `EXTENSION_TAGS`, and the tags in `NAMED_TAGS` without the
///    text that follows them
/// 3. Templates: `{{...}}` (brace-depth tracking)
/// 4. Links to files: `[[File:...]]`, and other names that end like a file
///
/// If the input already contains sentinels, or has too many regions, any change to
/// the text is refused when it is unmasked.
pub fn mask(text: &str) -> MaskedText {
    let blocked = MaskedText {
        masked: text.to_string(),
        regions: Vec::new(),
        blocked: true,
        original: text.to_string(),
    };
    if text.contains(is_sentinel) {
        return blocked;
    }

    let mut scanner = Scanner::new(text);
    let mut regions: Vec<String> = Vec::new();
    let mut result = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        if let Some(end) = scanner.protected_region(i) {
            let Some(sentinel) = sentinel(regions.len()) else {
                return blocked;
            };
            regions.push(text[i..end].to_string());
            result.push(sentinel);
            i = end;
        } else {
            result.push(c);
            i += c.len_utf8();
        }
    }

    MaskedText {
        masked: result,
        regions,
        blocked: false,
        original: text.to_string(),
    }
}

/// The first match of something at or after `from`, as its start and end.
#[derive(Clone, Copy)]
struct Search {
    from: usize,
    found: Option<(usize, usize)>,
}

/// Finds protected regions. It remembers the last searches, as a page with many
/// unclosed tags would otherwise be searched to its end for each of them.
struct Scanner<'a> {
    text: &'a str,
    /// The ends of `{{...}}` and `[[...]]`, by their start.
    pairs: HashMap<usize, usize>,
    comment_end: Option<Search>,
    tag_end: Option<Search>,
    closing_tags: [Option<Search>; EXTENSION_TAGS.len()],
}

/// Returns the remembered match if it is also the first one at or after `from`.
fn search(
    memory: &mut Option<Search>,
    from: usize,
    find: impl FnOnce() -> Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    if let Some(last) = memory
        && last.from <= from
        && last.found.is_none_or(|(start, _)| from <= start)
    {
        return last.found;
    }
    let found = find();
    *memory = Some(Search { from, found });
    found
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        let mut scanner = Self {
            text,
            pairs: HashMap::new(),
            comment_end: None,
            tag_end: None,
            closing_tags: [None; EXTENSION_TAGS.len()],
        };
        scanner.find_pairs();
        scanner
    }

    /// Matches braces and brackets, but not those in comments and tags.
    ///
    /// The characters it looks for are ASCII and cannot appear as continuation bytes
    /// in multi-byte UTF-8, so byte-level scanning is safe.
    fn find_pairs(&mut self) {
        let bytes = self.text.as_bytes();
        let (mut braces, mut brackets) = (Vec::new(), Vec::new());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'<'
                && let Some(end) = self.comment_or_tag(i)
            {
                i = end;
                continue;
            }
            // The last two brackets open the link in "[[[File:a.jpg]]]".
            if bytes[i..].starts_with(b"[[[") {
                i += 1;
                continue;
            }
            let opened = match bytes.get(i..i + 2) {
                Some(b"{{") => {
                    braces.push(i);
                    None
                }
                Some(b"[[") => {
                    brackets.push(i);
                    None
                }
                Some(b"}}") => braces.pop(),
                Some(b"]]") => brackets.pop(),
                _ => {
                    i += 1;
                    continue;
                }
            };
            i += 2;
            if let Some(start) = opened {
                self.pairs.insert(start, i);
            }
        }
    }

    /// Returns the end of the protected region that starts at `start`, if there is one.
    fn protected_region(&mut self, start: usize) -> Option<usize> {
        let rest = &self.text[start..];
        if rest.starts_with('<') {
            self.comment_or_tag(start).or_else(|| self.named_tag(start))
        } else if rest.starts_with("{{") || (rest.starts_with("[[") && is_file_link(rest)) {
            self.pairs.get(&start).copied()
        } else {
            None
        }
    }

    fn comment_or_tag(&mut self, start: usize) -> Option<usize> {
        let text = self.text;
        if text[start..].starts_with("<!--") {
            let from = start + 4;
            return search(&mut self.comment_end, from, || {
                text[from..]
                    .find("-->")
                    .map(|at| (from + at, from + at + 3))
            })
            .map(|(_, end)| end);
        }

        let index = EXTENSION_TAGS
            .iter()
            .position(|tag| starts_with_tag(&text[start..], tag))?;
        let open_end = self.tag_end(start)?;
        if text[..open_end].ends_with("/>") {
            return Some(open_end);
        }
        search(&mut self.closing_tags[index], open_end, || {
            find_closing_tag(text, open_end, EXTENSION_TAGS[index])
        })
        .map(|(_, end)| end)
    }

    /// The opening tag of a named reference or section. The name can also be used in a
    /// template, where it stays the same.
    fn named_tag(&mut self, start: usize) -> Option<usize> {
        let rest = &self.text[start..];
        let has_attributes = |tag: &&str| {
            starts_with_tag(rest, tag) && rest[1 + tag.len()..].starts_with(char::is_whitespace)
        };
        NAMED_TAGS.iter().find(|tag| has_attributes(tag))?;
        self.tag_end(start)
    }

    /// Returns the position after the next `>`.
    ///
    /// Known limitation: a literal `>` in an attribute (e.g., `<nowiki attr="a>b">`)
    /// ends the tag too early.
    fn tag_end(&mut self, start: usize) -> Option<usize> {
        let text = self.text;
        search(&mut self.tag_end, start, || {
            text[start..]
                .find('>')
                .map(|at| (start + at, start + at + 1))
        })
        .map(|(_, end)| end)
    }
}

/// Convenience: mask, transform, unmask. Returns original on any failure.
pub fn with_masking<F>(text: &str, f: F) -> Cow<'_, str>
where
    F: FnOnce(&str) -> String,
{
    if text.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut masked = mask(text);
    if masked.regions.is_empty() && !masked.blocked {
        // Nothing to mask — apply directly
        let result = f(text);
        if result == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(result)
        }
    } else {
        masked.transform(f);
        let result = masked.unmask();
        if result == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(result)
        }
    }
}

// --- Internal helpers ---

/// Extension tags we protect (case-insensitive).
const EXTENSION_TAGS: &[&str] = &[
    "nowiki",
    "pre",
    "code",
    "syntaxhighlight",
    "math",
    "source",
    "gallery",
    "score",
    "timeline",
    "chem",
    "ce",
    "templatedata",
    "graph",
    "mapframe",
    "maplink",
    "imagemap",
    "hiero",
];

/// Tags whose attributes we protect (case-insensitive).
const NAMED_TAGS: &[&str] = &["ref", "section"];

/// Whether the text starts with the opening tag `tag` (case-insensitive).
fn starts_with_tag(text: &str, tag: &str) -> bool {
    let Some(name) = text.get(1..1 + tag.len()) else {
        return false;
    };
    let after = &text[1 + tag.len()..];
    text.starts_with('<')
        && name.eq_ignore_ascii_case(tag)
        && (after.starts_with(|c: char| c == '>' || c.is_whitespace()) || after.starts_with("/>"))
}

/// Find the first `</tag>` at or after `from`. It may have spaces: `</tag >`.
fn find_closing_tag(text: &str, mut from: usize, tag: &str) -> Option<(usize, usize)> {
    let close = format!("</{tag}");
    loop {
        let start = from + find_case_insensitive(&text[from..], &close)?;
        from = start + close.len();
        let rest = text[from..].trim_start();
        if rest.starts_with('>') {
            return Some((start, text.len() - rest.len() + 1));
        }
    }
}

/// Case-insensitive substring search.
fn find_case_insensitive(haystack: &str, needle_lower: &str) -> Option<usize> {
    let needle_bytes = needle_lower.as_bytes();
    let haystack_bytes = haystack.as_bytes();
    if needle_bytes.len() > haystack_bytes.len() {
        return None;
    }
    for i in 0..=(haystack_bytes.len() - needle_bytes.len()) {
        if haystack_bytes[i..i + needle_bytes.len()]
            .iter()
            .zip(needle_bytes.iter())
            .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return Some(i);
        }
    }
    None
}

/// Check if a text that starts with `[[` links to a file. The namespace has another name on many
/// wikis, such as `Datei:`, so the end of the name counts too.
fn is_file_link(text: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        ".jpg", ".jpeg", ".png", ".gif", ".svg", ".webp", ".tif", ".tiff", ".xcf", ".pdf", ".djvu",
        ".ogg", ".oga", ".ogv", ".opus", ".mp3", ".wav", ".flac", ".mid", ".webm", ".mpg", ".mpeg",
        ".stl",
    ];
    let target = text[2..]
        .split(['|', ']', '[', '\n'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let Some((namespace, name)) = target.trim_start_matches(':').split_once(':') else {
        return false;
    };
    matches!(namespace.trim(), "file" | "image" | "media")
        || EXTENSIONS.iter().any(|extension| name.ends_with(extension))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Round-trip identity ---

    #[test]
    fn test_roundtrip_plain_text() {
        let text = "Hello, world! This is plain text.";
        let masked = mask(text);
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_html_comment() {
        let text = "Before <!-- this is hidden --> After";
        let masked = mask(text);
        assert!(masked.masked.contains(is_sentinel));
        assert!(!masked.masked.contains("this is hidden"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_nowiki() {
        let text = "Before <nowiki>[[not a link]]</nowiki> After";
        let masked = mask(text);
        assert!(!masked.masked.contains("[[not a link]]"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_pre() {
        let text = "Before <pre>  indented\n  code  </pre> After";
        let masked = mask(text);
        assert!(!masked.masked.contains("indented"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_code() {
        let text = "Inline <code>foo()</code> function";
        let masked = mask(text);
        assert!(!masked.masked.contains("foo()"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_syntaxhighlight() {
        let text = "Before <syntaxhighlight lang=\"rust\">fn main() {}</syntaxhighlight> After";
        let masked = mask(text);
        assert!(!masked.masked.contains("fn main()"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_math() {
        let text = "Formula: <math>E = mc^2</math> done";
        let masked = mask(text);
        assert!(!masked.masked.contains("E = mc^2"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_source() {
        let text = "<source lang=\"python\">print('hi')</source>";
        let masked = mask(text);
        assert!(!masked.masked.contains("print"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_template() {
        let text = "Before {{cite web|url=http://example.com|title=Test}} After";
        let masked = mask(text);
        assert!(!masked.masked.contains("cite web"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_nested_template() {
        let text = "{{outer|{{inner|arg}}|other}}";
        let masked = mask(text);
        assert_eq!(masked.regions.len(), 1); // entire nested template is one region
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_file_link() {
        let text = "See [[File:Example.png|thumb|Caption text]] here";
        let masked = mask(text);
        assert!(!masked.masked.contains("Example.png"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_image_link() {
        let text = "See [[Image:Photo.jpg|200px]] here";
        let masked = mask(text);
        assert!(!masked.masked.contains("Photo.jpg"));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_case_insensitive_tags() {
        let text = "A <NOWIKI>x</NOWIKI> B <Pre>y</Pre> C <CODE>z</CODE> D";
        let masked = mask(text);
        assert!(!masked.masked.contains('x'));
        assert!(!masked.masked.contains('y'));
        assert!(!masked.masked.contains('z'));
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_roundtrip_multiple_regions() {
        let text = "<!-- c1 --> text {{tmpl}} more <nowiki>nw</nowiki> end";
        let masked = mask(text);
        assert_eq!(masked.regions.len(), 3);
        assert_eq!(masked.unmask(), text);
    }

    // --- Transform preserves protected regions ---

    #[test]
    fn test_transform_does_not_affect_masked() {
        let text = "Replace THIS but not <nowiki>THIS</nowiki>";
        let mut masked = mask(text);
        masked.transform(|t| t.replace("THIS", "THAT"));
        let result = masked.unmask();
        assert_eq!(result, "Replace THAT but not <nowiki>THIS</nowiki>");
    }

    #[test]
    fn test_transform_does_not_affect_template() {
        let text = "Fix <b>bold</b> but not {{cite|<b>bold</b>}}";
        let mut masked = mask(text);
        masked.transform(|t| t.replace("<b>", "'''").replace("</b>", "'''"));
        let result = masked.unmask();
        assert!(result.contains("'''bold'''"));
        assert!(result.contains("{{cite|<b>bold</b>}}"));
    }

    #[test]
    fn test_transform_does_not_affect_comment() {
        let text = "Text <!-- <b>keep</b> --> more <b>fix</b>";
        let mut masked = mask(text);
        masked.transform(|t| t.replace("<b>", "'''").replace("</b>", "'''"));
        let result = masked.unmask();
        assert!(result.contains("<!-- <b>keep</b> -->"));
        assert!(result.contains("'''fix'''"));
    }

    // --- Fail-closed behavior ---

    #[test]
    fn test_sentinel_collision_fails_closed() {
        let text = "Text with \u{F0000} in {{it}}";
        assert_eq!(mask(text).try_unmask().as_deref(), Some(text));
        let mut masked = mask(text);
        masked.transform(|t| t.replace("Text", "text"));
        assert_eq!(masked.try_unmask(), None);
        assert_eq!(with_masking(text, |t| t.replace("it", "")), text);
    }

    #[test]
    fn test_unmask_fails_closed_on_deleted_sentinel() {
        let text = "Before {{template}} After";
        let mut masked = mask(text);
        // Simulate a transform that deletes the sentinel
        masked.transform(|_| "completely replaced".to_string());
        let result = masked.unmask();
        // Should return original since sentinel was lost
        assert_eq!(result, text);
    }

    #[test]
    fn test_unmask_fails_closed_on_duplicated_sentinel() {
        let text = "Before {{template}} After";
        let mut masked = mask(text);
        // Simulate a transform that duplicates the sentinel
        masked.transform(|t| format!("{} {}", t, t));
        let result = masked.unmask();
        // Should return original since sentinel appears twice
        assert_eq!(result, text);
    }

    // --- with_masking convenience ---

    #[test]
    fn test_with_masking_no_protected_regions() {
        let text = "Simple <b>bold</b> text";
        let result = with_masking(text, |t| t.replace("<b>", "'''").replace("</b>", "'''"));
        assert_eq!(result.as_ref(), "Simple '''bold''' text");
    }

    #[test]
    fn test_with_masking_with_protected_regions() {
        let text = "<b>fix</b> <nowiki><b>keep</b></nowiki>";
        let result = with_masking(text, |t| t.replace("<b>", "'''").replace("</b>", "'''"));
        assert_eq!(result.as_ref(), "'''fix''' <nowiki><b>keep</b></nowiki>");
    }

    #[test]
    fn test_with_masking_empty() {
        let result = with_masking("", |t| t.to_uppercase());
        assert_eq!(result.as_ref(), "");
    }

    // --- Edge cases ---

    #[test]
    fn test_unclosed_comment_not_masked() {
        let text = "Before <!-- unclosed comment";
        let masked = mask(text);
        assert!(masked.regions.is_empty());
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_unclosed_template_not_masked() {
        let text = "Before {{unclosed template";
        let masked = mask(text);
        assert!(masked.regions.is_empty());
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_unclosed_tag_not_masked() {
        let text = "Before <nowiki>unclosed tag";
        let masked = mask(text);
        assert!(masked.regions.is_empty());
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_regular_wikilink_not_masked() {
        let text = "See [[Article Name]] for details";
        let masked = mask(text);
        assert!(masked.regions.is_empty()); // regular links are NOT masked
        assert!(masked.masked.contains("[[Article Name]]"));
    }

    #[test]
    fn test_utf8_preserved() {
        let text = "Café <!-- héllo --> naïve {{Ñ|ñ}}";
        let masked = mask(text);
        let result = masked.unmask();
        assert_eq!(result, text);
    }

    #[test]
    fn test_empty_template() {
        let text = "A {{}} B";
        let masked = mask(text);
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_adjacent_protected_regions() {
        let text = "{{a}}{{b}}<!-- c --><nowiki>d</nowiki>";
        let masked = mask(text);
        assert_eq!(masked.regions.len(), 4);
        assert_eq!(masked.unmask(), text);
    }

    // --- Regression tests for code review findings ---

    #[test]
    fn test_braces_inside_html_comment_in_template() {
        // HIGH-2: }} inside a comment within a template must not close the template early
        let text = "{{template|<!-- }} -->|arg}}";
        let masked = mask(text);
        assert_eq!(masked.regions.len(), 1);
        assert_eq!(&masked.regions[0], text);
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_mixed_case_file_link() {
        // HIGH-1: mixed-case File:/Image: should be detected
        let text = "[[fIlE:Test.png|thumb]]";
        let masked = mask(text);
        assert_eq!(masked.regions.len(), 1);
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_mixed_case_image_link() {
        let text = "[[iMaGe:Photo.jpg|200px]]";
        let masked = mask(text);
        assert_eq!(masked.regions.len(), 1);
        assert_eq!(masked.unmask(), text);
    }

    #[test]
    fn test_regions_are_not_mixed_up() {
        let text = "{{a}} text 0 {{b}}";
        for swap in [("{{b}}", "{{a}}"), ("{{a}}", "{{b}}")] {
            let mut masked = mask(text);
            let find = |region: &str| {
                let index = masked.regions.iter().position(|r| r == region).unwrap();
                sentinel(index).unwrap().to_string()
            };
            let (from, to) = (find(swap.0), find(swap.1));
            masked.transform(|t| t.replace(&from, &to));
            assert_eq!(masked.try_unmask(), None);
        }
    }

    #[test]
    fn test_other_scripts() {
        for text in [
            "[[Россия]] и [[日本]]",
            "[[1999 – 2000 season]]",
            "x <日本語",
            "<ré>",
            "[[",
            "<",
        ] {
            let masked = mask(text);
            assert_eq!(masked.masked, text);
            assert_eq!(masked.unmask(), text);
        }
    }

    #[test]
    fn test_whole_text_is_one_region() {
        for text in [
            "[[Datei:x.jpg|mini|cap]]",
            "[[ File:x|cap [[link]] ]]",
            "[[Media:x.unknown]]",
            "[[:Файл:x.SVG]]",
            "<gallery>\nx.jpg|teh\n</gallery>",
            "<nowiki>a</nowikix></nowiki\n>",
            "<nowiki />",
            "{{a|<nowiki>}}</nowiki>|b}}",
            "<ref name=\"teh\">",
            "<ref name=teh />",
            "<section begin=teh />",
            "<!-- ]] {{ -->",
            "[[File:x|<nowiki>]]</nowiki>]]",
            "{{a|{{b}}|<!-- }} --><pre>}}</PRE>}}",
        ] {
            assert_eq!(mask(text).masked.chars().count(), 1, "{text}");
        }
        for text in ["<ref>teh</ref>", "[[Wikipedia:x]]", "[[x.jpg]]"] {
            assert_eq!(mask(text).masked, text);
        }
    }

    #[test]
    fn test_file_link_after_a_bracket() {
        for text in ["[[[File:teh.jpg]]]", "[[[[File:teh.jpg]]]]"] {
            let masked = mask(text);
            assert_eq!(masked.regions, ["[[File:teh.jpg]]"]);
            assert_eq!(masked.unmask(), text);
        }
    }

    #[test]
    fn test_unclosed_text_is_masked_fast() {
        let start = std::time::Instant::now();
        for part in [
            "{{a <pre> ",
            "{{a ",
            "<pre> ",
            "<pre ",
            "<!-- ",
            "{{a <!-- ",
            "[[File:a ",
            "<ref a ",
            "<pre></pre ",
            "{{a <pre></pre> ",
        ] {
            let mut text = part.repeat(500_000 / part.len());
            for end in ["", ">", "}}"] {
                text.push_str(end);
                assert_eq!(mask(&text).unmask(), text);
            }
        }
        // This took hours when each part was searched to the end of the text.
        assert!(start.elapsed().as_secs() < 60, "{:?}", start.elapsed());
    }
}
