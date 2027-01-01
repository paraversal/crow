//! Syntax highlighting for the preview's text: syntect's engine with the grammars of
//! `two-face` (bat's set) and a vendored one for `just`. Grammars name scopes; Crow maps
//! those to a few kinds and draws each in a theme role, so syntect's own themes are
//! never used. Loading grammars and highlighting are slow: call them off the main thread.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxDefinition, SyntaxReference, SyntaxSet};

static BUNDLED: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// The bundled set plus `just`. Linking a grammar into the set takes a quarter of a
/// second, so only a justfile pays for it.
static WITH_JUST: LazyLock<SyntaxSet> = LazyLock::new(|| {
    let mut builder = BUNDLED.clone().into_builder();
    match SyntaxDefinition::load_from_str(include_str!("../assets/syntaxes/Just.sublime-syntax"), true, None) {
        Ok(just) => builder.add(just),
        Err(error) => tracing::error!("just syntax: {error}"),
    }
    builder.build()
});

/// A grammar, found by file name or first line.
#[derive(Clone, Copy)]
pub struct Language {
    set: &'static SyntaxSet,
    syntax: &'static SyntaxReference,
}

impl Language {
    /// By whole file name (`Makefile`, `justfile`), then extension, then shebang or
    /// another telling first line. `None` is plain text.
    pub fn detect(path: &Path, first_line: &str) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let lower = name.to_ascii_lowercase();
        let extension = lower.rsplit_once('.').map(|(_, extension)| extension);
        if matches!(lower.as_str(), "justfile" | ".justfile") || extension == Some("just") || runs_just(first_line) {
            return Self::find(&WITH_JUST, "just");
        }
        let found = Self::find(&BUNDLED, name).or_else(|| {
            let token = match extension {
                Some("jsonc" | "json5" | "jsonl" | "ndjson") => "json",
                Some("command") => "sh",
                _ if lower == "containerfile" || lower.starts_with("dockerfile.") => "Dockerfile",
                _ => extension?,
            };
            Self::find(&BUNDLED, token)
        });
        let found = found.or_else(|| {
            let syntax = BUNDLED.find_syntax_by_first_line(first_line)?;
            Some(Self { set: &BUNDLED, syntax })
        });
        found.filter(|language| language.name() != "Plain Text")
    }

    fn find(set: &'static SyntaxSet, token: &str) -> Option<Self> {
        set.find_syntax_by_extension(token).map(|syntax| Self { set, syntax })
    }

    pub fn name(&self) -> &'static str {
        &self.syntax.name
    }
}

/// `#!/usr/bin/env just --justfile`, which no bundled grammar knows.
fn runs_just(first_line: &str) -> bool {
    first_line
        .strip_prefix("#!")
        .is_some_and(|command| command.split_whitespace().any(|word| word.rsplit('/').next() == Some("just")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Comment,
    Str,
    Number,
    /// Escapes, placeholders and named constants.
    Constant,
    Keyword,
    Type,
    Function,
    Parameter,
    /// A mapping's key or a markup tag.
    Key,
    Deleted,
}

impl Kind {
    pub const ALL: [Kind; 10] = [
        Kind::Comment,
        Kind::Str,
        Kind::Number,
        Kind::Constant,
        Kind::Keyword,
        Kind::Type,
        Kind::Function,
        Kind::Parameter,
        Kind::Key,
        Kind::Deleted,
    ];

    /// The theme role the preview draws this kind with.
    pub fn role(self) -> &'static str {
        match self {
            Kind::Comment => "fg-subtle",
            Kind::Str => "success",
            Kind::Number | Kind::Constant | Kind::Parameter => "warning",
            Kind::Keyword | Kind::Key => "accent",
            Kind::Type | Kind::Function => "info",
            Kind::Deleted => "error",
        }
    }
}

/// What one scope says about the text it covers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Draw(Kind),
    /// A keyword when it is a word (`and`, `not`), plain when it is a sign.
    Operator,
    /// Code again inside a string, a comment or a markup block.
    Plain,
}

/// Scope prefixes, most specific first: the first match decides.
static RULES: LazyLock<Vec<(Scope, Verdict)>> = LazyLock::new(|| {
    use Verdict::{Draw, Operator, Plain};
    [
        ("comment", Draw(Kind::Comment)),
        ("string", Draw(Kind::Str)),
        ("constant.numeric", Draw(Kind::Number)),
        ("constant.language", Draw(Kind::Keyword)),
        ("constant", Draw(Kind::Constant)),
        ("support.constant", Draw(Kind::Constant)),
        ("entity.name.constant", Draw(Kind::Constant)),
        ("keyword.operator", Operator),
        ("keyword", Draw(Kind::Keyword)),
        ("storage", Draw(Kind::Keyword)),
        ("variable.language", Draw(Kind::Keyword)),
        ("variable.parameter", Draw(Kind::Parameter)),
        ("variable.function", Draw(Kind::Function)),
        ("variable.annotation", Draw(Kind::Function)),
        ("entity.name.function", Draw(Kind::Function)),
        ("entity.name.macro", Draw(Kind::Function)),
        ("support.function", Draw(Kind::Function)),
        ("support.macro", Draw(Kind::Function)),
        ("entity.name.tag", Draw(Kind::Key)),
        ("entity.name.table", Draw(Kind::Type)),
        ("entity.name.section", Draw(Kind::Keyword)),
        ("entity.name.definition", Draw(Kind::Key)),
        ("entity.name", Draw(Kind::Type)),
        ("entity.other", Draw(Kind::Type)),
        ("support.type", Draw(Kind::Type)),
        ("support.class", Draw(Kind::Type)),
        ("markup.heading", Draw(Kind::Keyword)),
        ("markup.raw", Draw(Kind::Str)),
        ("markup.inserted", Draw(Kind::Str)),
        ("markup.deleted", Draw(Kind::Deleted)),
        ("meta.interpolation", Plain),
        ("meta.template.expression", Plain),
        ("meta.embedded", Plain),
        ("source", Plain),
    ]
    .into_iter()
    .map(|(prefix, verdict)| (Scope::new(prefix).expect("a valid scope"), verdict))
    .collect()
});

/// One file's highlighting state, fed line by line from the top.
pub struct Highlighter {
    language: Language,
    state: ParseState,
    stack: ScopeStack,
    /// What each scope seen so far means; a file uses few, a line uses them often.
    verdicts: HashMap<Scope, Option<Verdict>>,
    mapping_key: Scope,
    /// The grammar failed on a line: the rest of the file stays plain.
    failed: bool,
    buffer: String,
}

impl Highlighter {
    pub fn new(language: Language) -> Self {
        Self {
            language,
            state: ParseState::new(language.syntax),
            stack: ScopeStack::new(),
            verdicts: HashMap::new(),
            mapping_key: Scope::new("meta.mapping.key").expect("a valid scope"),
            failed: false,
            buffer: String::new(),
        }
    }

    /// The next line's highlighted ranges, sorted and non-overlapping.
    pub fn line(&mut self, line: &str) -> Vec<(Range<usize>, Kind)> {
        let mut spans = Vec::new();
        if self.failed {
            return spans;
        }
        self.buffer.clear();
        self.buffer.push_str(line);
        self.buffer.push('\n');
        let Ok(ops) = self.state.parse_line(&self.buffer, self.language.set) else {
            self.failed = true;
            return spans;
        };
        let mut start = 0;
        for (at, op) in ops {
            let end = at.min(line.len());
            if end > start {
                self.token(line, start..end, &mut spans);
                start = end;
            }
            if self.stack.apply(&op).is_err() {
                self.failed = true;
                return spans;
            }
        }
        if line.len() > start {
            self.token(line, start..line.len(), &mut spans);
        }
        spans
    }

    /// The start of a line too long to show whole. The cut would leave strings and
    /// brackets open, so the lines after it continue from the state before it.
    pub fn cut_line(&mut self, line: &str) -> Vec<(Range<usize>, Kind)> {
        let (state, stack) = (self.state.clone(), self.stack.clone());
        let spans = self.line(line);
        (self.state, self.stack) = (state, stack);
        spans
    }

    fn token(&mut self, line: &str, range: Range<usize>, spans: &mut Vec<(Range<usize>, Kind)>) {
        let text = &line[range.clone()];
        if text.trim().is_empty() {
            return;
        }
        match self.kind(text) {
            Some(kind) => match spans.last_mut() {
                Some((last, same)) if *same == kind && last.end == range.start => last.end = range.end,
                _ => spans.push((range, kind)),
            },
            // The Rust grammar marks only the standard library's types.
            None if self.language.name() == "Rust" => {
                spans.extend(
                    capitalized(text).map(|word| (range.start + word.start..range.start + word.end, Kind::Type)),
                );
            }
            None => {}
        }
    }

    fn kind(&mut self, text: &str) -> Option<Kind> {
        for scope in self.stack.as_slice().iter().rev() {
            let verdict = *self.verdicts.entry(*scope).or_insert_with(|| {
                RULES.iter().find(|(prefix, _)| prefix.is_prefix_of(*scope)).map(|(_, verdict)| *verdict)
            });
            match verdict {
                Some(Verdict::Draw(Kind::Str))
                    if self.stack.as_slice().iter().any(|scope| self.mapping_key.is_prefix_of(*scope)) =>
                {
                    return Some(Kind::Key);
                }
                Some(Verdict::Draw(kind)) => return Some(kind),
                Some(Verdict::Operator) => {
                    return text.chars().all(char::is_alphabetic).then_some(Kind::Keyword);
                }
                Some(Verdict::Plain) => return None,
                None => {}
            }
        }
        None
    }
}

/// The words in `text` that start with a capital letter.
fn capitalized(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    text.split(move |c| !is_word(c)).filter(|word| word.starts_with(char::is_uppercase)).map(move |word| {
        // `word` is a slice of `text`.
        let start = word.as_ptr() as usize - text.as_ptr() as usize;
        start..start + word.len()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(path: &str, first_line: &str) -> Option<&'static str> {
        Language::detect(Path::new(path), first_line).map(|language| language.name())
    }

    /// Every highlighted piece of `text`, as `(text, kind)`.
    fn pieces<'a>(path: &str, text: &'a str) -> Vec<(&'a str, Kind)> {
        let language = Language::detect(Path::new(path), text.lines().next().unwrap_or_default()).expect("a grammar");
        let mut highlighter = Highlighter::new(language);
        let mut pieces = Vec::new();
        for line in text.lines() {
            let spans = highlighter.line(line);
            for pair in spans.windows(2) {
                assert!(pair[0].0.end <= pair[1].0.start, "sorted and disjoint: {pair:?}");
            }
            pieces.extend(spans.into_iter().map(|(range, kind)| (&line[range], kind)));
        }
        assert!(!highlighter.failed, "{path} parses");
        pieces
    }

    #[track_caller]
    fn has(pieces: &[(&str, Kind)], text: &str, kind: Kind) {
        assert!(pieces.contains(&(text, kind)), "{text:?} as {kind:?} in {pieces:?}");
    }

    #[test]
    fn names_and_extensions_pick_the_language() {
        for (path, language) in [
            ("justfile", "Just"),
            ("Justfile", "Just"),
            (".justfile", "Just"),
            ("ci.just", "Just"),
            ("Makefile", "Makefile"),
            ("Dockerfile", "Dockerfile"),
            ("Dockerfile.dev", "Dockerfile"),
            ("Containerfile", "Dockerfile"),
            ("lib.rs", "Rust"),
            ("Cargo.TOML", "TOML"),
            ("Cargo.lock", "TOML"),
            ("tsconfig.jsonc", "JSON"),
            ("App.tsx", "TypeScriptReact"),
            ("main.swift", "Swift"),
            (".zshrc", "Bourne Again Shell (bash)"),
            ("setup.command", "Bourne Again Shell (bash)"),
        ] {
            assert_eq!(name(path, ""), Some(language), "{path}");
        }
        assert_eq!(name("notes.txt", "hello"), None);
        assert_eq!(name("LICENSE", "MIT License"), None);
    }

    #[test]
    fn a_first_line_picks_the_language_when_the_name_does_not() {
        for (first, language) in [
            ("#!/usr/bin/env python3", "Python"),
            ("#!/bin/zsh", "Bourne Again Shell (bash)"),
            ("#!/usr/bin/env just --justfile", "Just"),
            ("<?xml version=\"1.0\"?>", "XML"),
        ] {
            assert_eq!(name("script", first), Some(language), "{first}");
        }
        assert_eq!(name("tool.py", "#!/bin/sh"), Some("Python"), "the extension wins");
        assert_eq!(name("script", "#!/opt/adjust"), None);
    }

    #[test]
    fn rust_colors_across_lines() {
        let found = pieces(
            "lib.rs",
            "pub fn load(path: &Path) -> Result<Self, Error> { let n = 0x2a; // note\n/* one\ntwo */ let s = \"a\nb\";",
        );
        has(&found, "pub", Kind::Keyword);
        has(&found, "load", Kind::Function);
        has(&found, "path", Kind::Parameter);
        has(&found, "Path", Kind::Type);
        has(&found, "Error", Kind::Type);
        has(&found, "0x2a", Kind::Number);
        has(&found, "// note", Kind::Comment);
        has(&found, "two */", Kind::Comment);
        has(&found, "b\"", Kind::Str);
    }

    #[test]
    fn rust_lifetimes_are_not_strings() {
        let found = pieces("lib.rs", "fn f<'a>(x: &'a str) -> &'a str { x }");
        assert!(!found.iter().any(|(_, kind)| *kind == Kind::Str), "{found:?}");
    }

    #[test]
    fn data_formats_tell_keys_from_values() {
        let json = pieces("a.json", r#"{"ok": true, "n": 12, "s": "v"}"#);
        has(&json, "\"ok\"", Kind::Key);
        has(&json, "true", Kind::Keyword);
        has(&json, "12", Kind::Number);
        has(&json, "\"v\"", Kind::Str);
        let toml = pieces("a.toml", "[table]\nkey = \"v\" # c");
        has(&toml, "table", Kind::Type);
        has(&toml, "key", Kind::Key);
        has(&toml, "# c", Kind::Comment);
    }

    #[test]
    fn python_words_are_keywords_and_signs_are_plain() {
        let found = pieces("a.py", "x = not None");
        assert_eq!(found, [("not", Kind::Keyword), ("None", Kind::Keyword)]);
    }

    #[test]
    fn a_diff_colors_its_sides() {
        let found = pieces("a.diff", "+new\n-old");
        assert_eq!(found, [("+new", Kind::Str), ("-old", Kind::Deleted)]);
    }

    #[test]
    fn markdown_highlights_fenced_code() {
        let found = pieces("a.md", "# Title\n\n```rust\nlet x = 1;\n```");
        has(&found, "Title", Kind::Keyword);
        has(&found, "let", Kind::Keyword);
        has(&found, "1", Kind::Number);
    }

    const JUSTFILE: &str = r#"set dotenv-load
set shell := ["bash", "-c"]
import? 'other.just'
export V := if os() == "macos" { "a" } else { `uname` }
next := "x"

# Build it
[private, group('dev')]
@build target="debug" +args: clean (test target "x") && done
    @echo "hi {{target}}" {{ uppercase(args) }} a#b # note
    cargo build

alias b := build

py name:
    #!/usr/bin/env python3
    import os

    def f(x): return "{{name}}"

sh:
    #!/usr/bin/env bash
    if true; then echo "$HOME"; fi
last:
"#;

    #[test]
    fn just_colors_recipes_parameters_and_dependencies() {
        let found = pieces("justfile", JUSTFILE);
        has(&found, "set", Kind::Keyword);
        has(&found, "dotenv-load", Kind::Key);
        has(&found, "import", Kind::Keyword);
        has(&found, "export", Kind::Keyword);
        has(&found, "if", Kind::Keyword);
        has(&found, "os", Kind::Function);
        has(&found, "`uname`", Kind::Str);
        has(&found, "# Build it", Kind::Comment);
        has(&found, "[private", Kind::Function);
        has(&found, "build", Kind::Function);
        has(&found, "target", Kind::Parameter);
        has(&found, "args", Kind::Parameter);
        has(&found, "\"debug\"", Kind::Str);
        has(&found, "clean", Kind::Function);
        has(&found, "test", Kind::Function);
        has(&found, "done", Kind::Function);
        has(&found, "uppercase", Kind::Function);
        has(&found, "# note", Kind::Comment);
        has(&found, "last", Kind::Function);
        assert!(!found.iter().any(|(text, _)| text.contains("a#b")), "a # inside a word starts no comment");
        let hi = found.iter().position(|piece| *piece == ("\"hi ", Kind::Str)).expect("the string before {{");
        assert_eq!(found[hi + 1], ("\"", Kind::Str), "the interpolation inside it is not string");
    }

    #[test]
    fn just_shebang_bodies_use_their_own_language() {
        let found = pieces("justfile", JUSTFILE);
        has(&found, "    #!/usr/bin/env python3", Kind::Comment);
        has(&found, "def", Kind::Keyword);
        has(&found, "f", Kind::Function);
        has(&found, "x", Kind::Parameter);
        has(&found, "echo", Kind::Function);
        has(&found, "fi", Kind::Keyword);
    }

    #[test]
    fn crows_own_justfile_highlights() {
        let text = include_str!("../../../justfile");
        let found = pieces("justfile", text);
        has(&found, "default", Kind::Function);
        has(&found, "args", Kind::Parameter);
    }

    /// The grammars' licence texts come packed inside `two-face`; `scripts/notices.sh`
    /// reads them from here. `CROW_UPDATE_DOCS=1` rewrites the file.
    #[test]
    fn the_grammars_licences_are_written_out() {
        let listing = two_face::acknowledgement::listing();
        let mut text = String::new();
        for license in listing.for_syntaxes().iter().filter(|license| license.needs_acknowledgement()) {
            let of = license.rel_path.parent().unwrap_or(&license.rel_path).display();
            text.push_str(&format!("### {of}\n\n```text\n{}\n```\n\n", license.text.trim()));
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/syntaxes/two-face-LICENSES.md");
        if std::env::var_os("CROW_UPDATE_DOCS").is_some() {
            std::fs::write(&path, &text).expect("write the licences");
        }
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            written == text,
            "run CROW_UPDATE_DOCS=1 cargo test -p crow-app grammars_licences, then scripts/notices.sh"
        );
    }

    #[test]
    fn a_cut_line_leaves_the_state_alone() {
        let mut highlighter = Highlighter::new(Language::detect(Path::new("a.json"), "").expect("JSON"));
        assert!(!highlighter.cut_line("{\"open").is_empty());
        let next = highlighter.line("{\"a\": 1}");
        assert_eq!(next, [(1..4, Kind::Key), (6..7, Kind::Number)]);
    }

    #[test]
    fn non_ascii_ranges_stay_on_char_boundaries() {
        let found = pieces("lib.rs", "let café = \"héllo\"; // naïve");
        has(&found, "\"héllo\"", Kind::Str);
        has(&found, "// naïve", Kind::Comment);
    }
}
