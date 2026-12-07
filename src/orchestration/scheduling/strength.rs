//! Review strength from the changed paths.
//!
//! This is a safety gate, so every rule fails toward more review: whatever grants
//! documentation status matches exactly, whatever takes it away (or makes the
//! review strict) matches case-insensitively on any path component, and a path the
//! rules do not clearly recognise is never documentation.
#![allow(dead_code)]

use std::collections::BTreeSet;

use super::{ChangedPath, ReviewLevel, ReviewStrength, StrictReason, REVIEW_STRENGTH_PATHS};

/// Prose files. They are documentation only under a `docs`/`doc` directory or with a
/// well-known documentation name; any other Markdown or text file may be read by an
/// agent or a build (`notes.md`, `requirements.txt`) and is not documentation.
const TEXT_EXTENSIONS: &[&str] = &["md", "mdx", "rst", "adoc", "txt"];
/// Directories whose prose files are documentation.
const TEXT_DOCS_DIRS: &[&str] = &["docs", "doc"];
/// File-name prefixes (exact case) that are documentation at any depth.
const DOC_NAME_PREFIXES: &[&str] = &[
    "README",
    "CHANGELOG",
    "LICENSE",
    "CONTRIBUTING",
    "NOTICE",
    "AUTHORS",
];
/// Images are documentation only under a `docs` directory.
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "svg"];
/// Files under these directories (any depth, any case) are read by the program or by
/// agents. Dot directories are already excluded by the hidden-component rule; they are
/// listed so that rule is not the only guard.
const NOT_DOCS_DIRS: &[&str] = &[
    "src", "assets", "locales", "skills", "prompts", ".claude", ".cursor", ".github", ".codex",
    ".agents",
];
/// Agent instruction files act as code, wherever they are (any case).
const AGENT_FILES: &[&str] = &[
    "agents.md",
    "claude.md",
    "gemini.md",
    "skill.md",
    "copilot-instructions.md",
    "llms.txt",
    ".cursorrules",
];
/// Agent rule files by extension (any case).
const AGENT_EXTENSIONS: &[&str] = &["mdc"];

const PERMISSION_WORDS: &[&str] = &[
    "auth",
    "authz",
    "permission",
    "permissions",
    "acl",
    "token",
    "tokens",
    "credential",
    "credentials",
    "secret",
    "secrets",
    "pairing",
    "policy",
    "security",
];
const MIGRATION_WORDS: &[&str] = &["migration", "migrations", "schema"];
const MONEY_WORDS: &[&str] = &[
    "billing", "payment", "payments", "invoice", "invoices", "price", "pricing", "refund",
    "refunds", "wallet", "currency", "credit", "credits",
];

pub(crate) fn classify(changes: &[ChangedPath]) -> ReviewStrength {
    if changes.is_empty() {
        return ReviewStrength::default();
    }
    let mut all_docs = true;
    let mut reasons = BTreeSet::new();
    let mut paths = Vec::new();
    for change in changes {
        if is_docs(&change.path) && change.old_path.as_deref().is_none_or(is_docs) {
            continue;
        }
        all_docs = false;
        let mut matched: Option<&str> = None;
        if change.schema_sql {
            reasons.insert(StrictReason::Migrations);
            matched = Some(&change.path);
        }
        for path in std::iter::once(change.path.as_str()).chain(change.old_path.as_deref()) {
            let found = strict_reasons(path);
            if !found.is_empty() {
                reasons.extend(found);
                matched.get_or_insert(path);
            }
        }
        if let Some(path) = matched {
            if paths.len() < REVIEW_STRENGTH_PATHS {
                paths.push(path.to_owned());
            }
        }
    }
    let level = if all_docs {
        ReviewLevel::Skip
    } else if reasons.is_empty() {
        ReviewLevel::Standard
    } else {
        ReviewLevel::Strict
    };
    ReviewStrength {
        level,
        reasons: reasons.into_iter().collect(),
        paths,
    }
}

/// Whether one path is documentation. Paths come from a repository an agent wrote
/// to: anything unusual (empty, absolute, `.`/`..` or hidden components, empty
/// components, a trailing slash, backslashes, control or replacement characters,
/// upper-case extensions) is not documentation.
fn is_docs(path: &str) -> bool {
    if path.contains(['\\', '\u{FFFD}']) || path.chars().any(char::is_control) {
        return false;
    }
    let components: Vec<&str> = path.split('/').collect();
    if components
        .iter()
        .any(|c| c.is_empty() || c.starts_with('.'))
    {
        return false;
    }
    let Some((name, dirs)) = components.split_last() else {
        return false;
    };
    if dirs
        .iter()
        .any(|d| NOT_DOCS_DIRS.iter().any(|n| d.eq_ignore_ascii_case(n)))
        || AGENT_FILES.iter().any(|n| name.eq_ignore_ascii_case(n))
    {
        return false;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if AGENT_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return false;
    }
    let in_dir = |list: &[&str]| dirs.iter().any(|d| list.contains(d));
    if TEXT_EXTENSIONS.contains(&ext) {
        return in_dir(TEXT_DOCS_DIRS) || DOC_NAME_PREFIXES.iter().any(|p| name.starts_with(p));
    }
    IMAGE_EXTENSIONS.contains(&ext) && in_dir(&["docs"])
}

fn strict_reasons(path: &str) -> Vec<StrictReason> {
    let words = words(path);
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    let sql = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("sql"));
    let mut out = Vec::new();
    if has(PERMISSION_WORDS) {
        out.push(StrictReason::Permissions);
    }
    if sql || has(MIGRATION_WORDS) {
        out.push(StrictReason::Migrations);
    }
    if has(MONEY_WORDS) {
        out.push(StrictReason::Money);
    }
    out
}

/// Lowercased words of a path: split on every non-alphanumeric character (a superset
/// of `/ _ - .`) and where a lower-case letter or digit meets an upper-case letter.
fn words(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut after_lower_or_digit = false;
    for c in path.chars() {
        let boundary = !c.is_alphanumeric() || (c.is_uppercase() && after_lower_or_digit);
        if boundary && !word.is_empty() {
            out.push(std::mem::take(&mut word));
        }
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
            after_lower_or_digit = c.is_lowercase() || c.is_numeric();
        } else {
            after_lower_or_digit = false;
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Reads `git diff --numstat -M -z`: `a\td\tpath\0`, renames `a\td\t\0old\0new\0`,
/// binary counts `-`. Output that is broken anywhere (cut off, a missing final NUL, a
/// count that is not a number, a rename without its new path) yields an empty list,
/// which `classify` turns into `Standard`: dropping only the broken record could leave
/// a docs-only list and skip review.
pub(crate) fn parse_numstat_z(out: &str) -> Vec<ChangedPath> {
    parse_records(out).unwrap_or_default()
}

fn parse_records(out: &str) -> Option<Vec<ChangedPath>> {
    if out.is_empty() {
        return Some(Vec::new());
    }
    let body = out.strip_suffix('\0')?;
    let mut fields = body.split('\0');
    let mut changes = Vec::new();
    while let Some(head) = fields.next() {
        let mut parts = head.splitn(3, '\t');
        let additions = count(parts.next()?)?;
        let deletions = count(parts.next()?)?;
        let path = parts.next()?;
        let (old_path, path) = if path.is_empty() {
            (Some(fields.next()?), fields.next()?)
        } else {
            (None, path)
        };
        if path.is_empty() || old_path == Some("") {
            return None;
        }
        changes.push(ChangedPath {
            path: path.to_owned(),
            old_path: old_path.map(str::to_owned),
            additions,
            deletions,
            schema_sql: false,
        });
    }
    Some(changes)
}

/// `-` is a binary file (`Some(None)`); only plain ASCII digits are a count, saturated
/// at `u32::MAX`; anything else is broken (`None`).
fn count(field: &str) -> Option<Option<u32>> {
    if field == "-" {
        return Some(None);
    }
    if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = field
        .parse::<u64>()
        .map_or(u32::MAX, |n| u32::try_from(n).unwrap_or(u32::MAX));
    Some(Some(n))
}

/// `(CREATE|ALTER|DROP)\s+(TABLE|INDEX)\b`, case-insensitive, over the added lines
/// joined by newlines (so a statement split across lines still counts). Like the
/// pattern, there is no word boundary before the verb. One modifier word between verb
/// and noun (`CREATE UNIQUE INDEX`, `CREATE TEMP TABLE`) also counts: it only adds
/// review.
pub(crate) fn has_schema_statement<'a>(added_lines: impl IntoIterator<Item = &'a str>) -> bool {
    const MODIFIERS: &[&str] = &["unique", "temp", "temporary", "virtual"];
    let mut text = String::new();
    for line in added_lines {
        text.push_str(line);
        text.push('\n');
    }
    text.make_ascii_lowercase();
    ["create", "alter", "drop"].iter().any(|verb| {
        text.match_indices(verb).any(|(at, _)| {
            let Some(object) = after_word(&text[at..], verb) else {
                return false;
            };
            let object = MODIFIERS
                .iter()
                .find_map(|m| after_word(object, m))
                .unwrap_or(object);
            ["table", "index"].iter().any(|noun| {
                object.strip_prefix(noun).is_some_and(|after| {
                    !after
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
                })
            })
        })
    })
}

/// The text after `word` and at least one whitespace character, if `text` starts so.
fn after_word<'t>(text: &'t str, word: &str) -> Option<&'t str> {
    let rest = text.strip_prefix(word)?;
    let trimmed = rest.trim_start();
    (trimmed.len() < rest.len()).then_some(trimmed)
}

/// Extra instructions for a strict review; empty unless the level is `Strict`.
pub(crate) fn strict_addendum(strength: &ReviewStrength) -> String {
    if strength.level != ReviewLevel::Strict {
        return String::new();
    }
    let mut text = String::from(
        "This change touches sensitive code, so review it strictly. Name the file and line for every issue you raise.",
    );
    for reason in &strength.reasons {
        text.push_str("\n\n");
        text.push_str(match reason {
            StrictReason::Permissions => {
                "Permissions: check that every entry point verifies who the caller is and what the caller may do, \
                 that no path skips the check, and that no token, credential or secret is logged or returned."
            }
            StrictReason::Migrations => {
                "Migrations: check that each schema change is safe on existing rows (defaults, nullability, \
                 backfills) and runs exactly once, including when the program restarts part way through."
            }
            StrictReason::Money => {
                "Money: check that amounts are rounded exactly once, that no sum or product can overflow, \
                 and that retrying an operation cannot charge or refund twice."
            }
        });
    }
    if !strength.paths.is_empty() {
        text.push_str("\n\nFiles that made this review strict: ");
        text.push_str(&strength.paths.join(", "));
        text.push('.');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::super::{ReviewLevel, StrictReason};
    use super::*;

    fn p(path: &str) -> ChangedPath {
        ChangedPath {
            path: path.into(),
            old_path: None,
            additions: Some(1),
            deletions: Some(0),
            schema_sql: false,
        }
    }

    #[test]
    fn docs_only_skips_and_anything_else_does_not() {
        assert_eq!(
            classify(&[p("docs/guide.md"), p("README.md"), p("docs/img/flow.png")]).level,
            ReviewLevel::Skip
        );
        assert_eq!(classify(&[]).level, ReviewLevel::Standard);
        assert_eq!(
            classify(&[p("docs/guide.md"), p("src/lib.rs")]).level,
            ReviewLevel::Standard
        );
        assert_eq!(
            classify(&[p("src/orchestration/prompts/lead.md")]).level,
            ReviewLevel::Standard
        );
        assert_eq!(classify(&[p("AGENTS.md")]).level, ReviewLevel::Standard);
    }

    #[test]
    fn renames_and_generated_files_are_classified_by_both_paths_and_never_as_docs() {
        let ren = |old: &str, new: &str| ChangedPath {
            old_path: Some(old.into()),
            additions: Some(0),
            deletions: Some(0),
            ..p(new)
        };
        assert_eq!(
            classify(&[ren("docs/a.md", "docs/b.md")]).level,
            ReviewLevel::Skip
        );
        assert_eq!(
            classify(&[ren("src/a.rs", "docs/a.md")]).level,
            ReviewLevel::Standard
        );
        let s = classify(&[ren("src/store/migrations/0007.sql", "docs/old/0007.md")]);
        assert_eq!(
            (s.level, s.reasons.clone()),
            (ReviewLevel::Strict, vec![StrictReason::Migrations])
        );
        assert_eq!(classify(&[p("Cargo.lock")]).level, ReviewLevel::Standard);
        assert_eq!(
            classify(&[p("docs/openapi.json")]).level,
            ReviewLevel::Standard
        );
        assert_eq!(
            classify(&[p("docs/security.md"), p("docs/pricing.md")]).level,
            ReviewLevel::Skip
        ); // docs win over strict words
    }

    #[test]
    fn sensitive_paths_and_schema_statements_make_the_review_strict() {
        let s = classify(&[
            p("src/mcp/run_tokens.rs"),
            p("src/billing/invoice.rs"),
            ChangedPath {
                schema_sql: true,
                ..p("src/tasks/attempts.rs")
            },
        ]);
        assert_eq!(
            s.reasons,
            vec![
                StrictReason::Permissions,
                StrictReason::Migrations,
                StrictReason::Money
            ]
        );
        assert_eq!(
            classify(&[p("src/text/tokenizer.rs")]).level,
            ReviewLevel::Standard
        );
        assert!(has_schema_statement([
            "let x = 1;",
            "  alter table tasks add column run_id TEXT;"
        ]));
        assert!(!has_schema_statement(["let table = create();"]));
        // Extra boundaries: a statement split over lines and other whitespace still counts;
        // `\b` after the object word holds; camelCase words and repeated reasons.
        assert!(has_schema_statement([
            "CREATE",
            "\tUNIQUE INDEX x ON t (a);"
        ]));
        assert!(has_schema_statement(["Drop\tIndex idx_a;"]));
        assert!(has_schema_statement(["create", "  table t (id int);"]));
        assert!(!has_schema_statement([
            "drop tables_cache();",
            "created table",
            "alter_table()"
        ]));
        let many: Vec<ChangedPath> = (0..7).map(|n| p(&format!("src/auth/m{n}.rs"))).collect();
        let s = classify(&[many.as_slice(), &[p("src/ui/userPermissions.ts")]].concat());
        assert_eq!(
            (s.level, s.reasons.clone(), s.paths.len()),
            (ReviewLevel::Strict, vec![StrictReason::Permissions], 5)
        );
        assert_eq!(s.paths[0], "src/auth/m0.rs");
    }

    #[test]
    fn odd_paths_are_never_docs() {
        // Granting docs matches exactly (lowercase extension, a `docs` directory); anything
        // that removes docs status matches case-insensitively on any component.
        for odd in [
            "",
            "/etc/notes.md",
            "../outside.md",
            "docs/../src/x.md",
            "./docs/a.md",
            "docs//a.md",
            "docs/",
            "docs/guide.md/",
            "README.MD",
            "readme",
            "Docs/img/flow.png",
            "docs/img/FLOW.PNG",
            "pkg/Src/notes.md",
            "agents.md",
            "tools/Skill.md",
            ".github/notes.md",
            "requirements.txt",
            "CMakeLists.txt",
            ".md",
            "docs/\u{FFFD}.md",
            "docs\\guide.md",
        ] {
            assert_ne!(classify(&[p(odd)]).level, ReviewLevel::Skip, "{odd:?}");
        }
    }

    #[test]
    fn only_known_documentation_counts_as_documentation() {
        for (path, docs) in [
            ("CLAUDE.md", false),
            ("GEMINI.md", false),
            ("docs/AGENTS.md", false),
            ("docs/claude.md", false),
            ("docs/llms.txt", false),
            ("docs/github/copilot-instructions.md", false),
            ("docs/rules/x.MDC", false),
            (".cursor/rules/x.mdc", false),
            (".cursorrules", false),
            (".claude/commands/review.md", false),
            ("pkg/skills/x/README.md", false),
            ("notes.md", false),
            ("tools/plan.txt", false),
            ("LICENSE", false),
            ("Makefile", false),
            ("docs/guide.md", true),
            ("doc/intro.rst", true),
            ("docs/notes.txt", true),
            ("README.md", true),
            ("crates/x/README.md", true),
            ("CHANGELOG.md", true),
            ("LICENSE.txt", true),
            ("docs/img/flow.svg", true),
        ] {
            let level = classify(&[p(path)]).level;
            assert_eq!(level == ReviewLevel::Skip, docs, "{path:?} gave {level:?}");
        }
    }

    #[test]
    fn numstat_with_renames_and_binaries_parses() {
        // `\0` and the next record's `0` are split so the literal is not read as an octal escape.
        let v = parse_numstat_z(concat!(
            "3\t1\tsrc/a.rs\0-\t-\tdocs/x.png\0",
            "0\t0\t\0docs/a.md\0docs/b.md\0"
        ));
        assert_eq!(v.len(), 3);
        assert_eq!(
            (v[1].additions, v[2].old_path.as_deref(), v[2].path.as_str()),
            (None, Some("docs/a.md"), "docs/b.md")
        );
    }

    #[test]
    fn broken_numstat_yields_nothing_so_review_is_never_skipped() {
        let good = "1\t0\tdocs/a.md\0";
        for broken in [
            format!("{good}1\t0\tsrc/au"),          // cut off, no final NUL
            format!("{good}0\t0\t\0docs/x.md\0"),   // rename cut after the old path
            format!("{good}0\t0\t\0docs/x.md"),     // rename cut inside the new path
            format!("{good}x\t0\tsrc/a.rs\0"),      // count that is not a number
            format!("{good}+1\t0\tsrc/a.rs\0"),     // signed count
            format!("{good}1\tsrc/a.rs\0"),         // missing field
            format!("{good}1\t0\t\0\0docs/y.md\0"), // empty old path
            format!("rc/a.rs\0{good}"),             // cut at the front (output tail)
        ] {
            assert_eq!(parse_numstat_z(&broken), Vec::new(), "{broken:?}");
            assert_eq!(
                classify(&parse_numstat_z(&broken)).level,
                ReviewLevel::Standard
            );
        }
        assert_eq!(parse_numstat_z(""), Vec::new());
        // Paths may contain tabs under -z; huge counts saturate.
        let v = parse_numstat_z("99999999999\t2\tdocs/a\tb.md\0");
        assert_eq!(
            (v[0].additions, v[0].path.as_str()),
            (Some(u32::MAX), "docs/a\tb.md")
        );
    }
}
