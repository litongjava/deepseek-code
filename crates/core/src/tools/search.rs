//! Glob and Grep, aligned with the reference CLI's ripgrep-backed tools:
//! .gitignore is respected, hidden files are searched, `.git` never is.
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

mod batch;
pub(crate) use batch::execute;
#[cfg(test)]
mod batch_tests;

const GLOB_LIMIT: usize = 100;
const GLOB_MAX_PATTERNS: usize = 50;
const DEFAULT_HEAD_LIMIT: usize = 250;
const MAX_LINE_CHARS: usize = 500;

pub fn definitions() -> Vec<super::ToolDefinition> {
    vec![
        super::ToolDefinition {
            summary: Some("Find files by glob pattern".into()),
            name: "Glob".into(),
            description: "Find files by glob pattern(s). Glob walks the directory (the working directory by default), skips .git and .gitignore matches, and matches `pattern` (or all entries in `patterns` in a single walk) against each file path. Results are deduplicated file paths ordered newest first and capped at 100 per search. Use `searches` for independent searches in one call, including different directories; results are grouped in request order. Prefer Glob over shell find.".into(),
            input_schema: batch::schema(json!({
                "type": "object",
                "properties": {
                    "pattern": {"description": "Single glob pattern matched against file paths, such as \"src/**/*.rs\". Provide either pattern or patterns.", "type": "string"},
                    "patterns": {"description": "Multiple glob patterns matched in a single directory walk, such as [\"src/**/*.rs\", \"crates/**/Cargo.toml\"]. Results are deduplicated and ordered newest first.", "type": "array", "items": {"type": "string"}, "minItems": 1},
                    "path": {"description": "Directory to walk; defaults to the working directory.", "type": "string"}
                },
                "oneOf": [{"required":["pattern"]}, {"required":["patterns"]}],
                "additionalProperties": false
            })),
        },
        super::ToolDefinition {
            summary: Some("Search file contents with a regular expression".into()),
            name: "Grep".into(),
            description: r#"Search file contents using regular expressions (powered by ripgrep). Use Grep to find unknown content or file locations; use Read directly when inspecting a known file's contents. Write patterns in ripgrep (Rust) regex syntax, which differs from POSIX grep syntax (for example, escape braces as `\{` to match a literal `{`). Grep walks the path recursively, honors .gitignore, searches hidden files by default, and skips .git and binary files. output_mode selects the result shape: files_with_matches (default) lists paths, content shows matching lines with optional context, count reports matches per file. head_limit caps the result at 250 entries by default and 0 removes the cap; offset skips entries. Narrow the walk with glob or type; multiline lets a pattern span lines. Put several independent searches in one call via `searches`, e.g. {"searches":[{"pattern":"fn static_decision","path":"crates/core/src/permissions"},{"pattern":"covered_gh_write","glob":"*.rs"}]}; results are grouped in request order. Use built-in `rg` when chaining with pipes or `&&` in Bash."#.into(),
            input_schema: batch::schema(json!({
                "type": "object",
                "properties": {
                    "pattern": {"description": "Regular expression to match, using Rust regex syntax.", "type": "string"},
                    "path": {"description": "File or directory to search; defaults to the working directory.", "type": "string"},
                    "glob": {"description": "Glob filter for walked paths such as \"*.rs\" or \"src/**\"; separate several with spaces.", "type": "string"},
                    "output_mode": {"description": "Result shape: \"files_with_matches\" (default), \"content\" or \"count\".", "type": "string", "enum": ["content", "files_with_matches", "count"]},
                    "-B": {"description": "Context lines before each match; only used with output_mode \"content\".", "type": "number"},
                    "-A": {"description": "Context lines after each match; only used with output_mode \"content\".", "type": "number"},
                    "-C": {"description": "Same as context.", "type": "number"},
                    "context": {"description": "Context lines on both sides of each match; only used with output_mode \"content\".", "type": "number"},
                    "-n": {"description": "Prefix lines with 1-based line numbers; true by default in content mode.", "type": "boolean"},
                    "-i": {"description": "Match without regard to case.", "type": "boolean"},
                    "-o": {"description": "Emit only the matched text, one match per line, in content mode.", "type": "boolean"},
                    "type": {"description": "File type filter such as \"js\", \"py\" or \"rust\", using the built-in type list.", "type": "string"},
                    "head_limit": {"description": "Maximum entries to return; defaults to 250, and 0 means unlimited.", "type": "number"},
                    "offset": {"description": "Entries to skip before head_limit; defaults to 0.", "type": "number"},
                    "multiline": {"description": "Let . match newlines so a pattern can span lines; off by default.", "type": "boolean"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            })),
        },
    ]
}

fn walker(root: &Path) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git");
    builder
}

fn modified(path: &Path) -> SystemTime {
    path.metadata()
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Most recently modified first, then by path for a stable order.
fn sort_by_mtime(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|path| (std::cmp::Reverse(modified(path)), path.clone()));
}

fn format_search_path(path: &Path, cwd: &str, forward_slashes: bool) -> String {
    let format = |path: &Path, cwd: &Path| {
        super::format_path(path.strip_prefix(cwd).unwrap_or(path), forward_slashes)
    };
    // A root such as `../other` lexically starts with cwd after resolution, but can leave it.
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        if let (Ok(path), Ok(cwd)) = (dunce::canonicalize(path), dunce::canonicalize(cwd)) {
            return format(&path, &cwd);
        }
    }
    format(path, Path::new(cwd))
}

fn parse_glob_patterns(input: &Value) -> Result<Vec<String>> {
    let has_single = input.get("pattern").is_some_and(|v| !v.is_null());
    let has_many = input.get("patterns").is_some_and(|v| !v.is_null());
    anyhow::ensure!(
        !(has_single && has_many),
        "Provide either pattern or patterns, not both"
    );
    if has_many {
        let items = input["patterns"]
            .as_array()
            .ok_or_else(|| anyhow!("patterns must be an array of glob strings"))?;
        anyhow::ensure!(!items.is_empty(), "patterns must not be empty");
        anyhow::ensure!(
            items.len() <= GLOB_MAX_PATTERNS,
            "patterns supports at most {GLOB_MAX_PATTERNS} entries"
        );
        let mut patterns = Vec::with_capacity(items.len());
        for item in items {
            let pat = item
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("each entry in patterns must be a non-empty string"))?;
            patterns.push(pat.to_owned());
        }
        Ok(patterns)
    } else {
        let pat = input["pattern"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("pattern or patterns required"))?;
        Ok(vec![pat.to_owned()])
    }
}

pub fn glob(input: Value, cwd: &str) -> Result<Value> {
    execute("Glob", input, cwd, None)
}

fn glob_one(input: Value, cwd: &str) -> Result<Value> {
    let patterns = parse_glob_patterns(&input)?;
    let base = super::resolve_read_path(input["path"].as_str().unwrap_or(cwd), cwd)?;
    anyhow::ensure!(
        Path::new(&base).is_dir(),
        "Directory does not exist: {base}"
    );
    let mut set_builder = globset::GlobSetBuilder::new();
    for pattern in &patterns {
        set_builder.add(
            globset::GlobBuilder::new(&pattern.replace('\\', "/"))
                .literal_separator(true)
                .build()?,
        );
    }
    let matcher = set_builder.build()?;
    let base_path = Path::new(&base);
    let mut files = Vec::new();
    for entry in walker(base_path).build().filter_map(|e| e.ok()) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(base_path)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if matcher.is_match(&relative)
            || matcher.is_match(path.to_string_lossy().replace('\\', "/"))
        {
            files.push(path.to_path_buf());
        }
    }
    sort_by_mtime(&mut files);
    let total = files.len();
    files.truncate(GLOB_LIMIT);
    let forward_slashes = super::uses_brush_shell();
    let files: Vec<String> = files
        .iter()
        .map(|p| format_search_path(p, cwd, forward_slashes))
        .collect();
    let mut content = if files.is_empty() {
        "No files found".to_owned()
    } else {
        files.join("\n")
    };
    if total > GLOB_LIMIT {
        content.push_str(&format!("\n(Results are truncated to the {GLOB_LIMIT} most recently modified of {total} files. Use a more specific path or pattern.)"));
    }
    Ok(json!({"content": content, "files": files, "count": total, "truncated": total > GLOB_LIMIT}))
}

struct Options {
    mode: String,
    before: usize,
    after: usize,
    line_numbers: bool,
    only_matching: bool,
    multiline: bool,
}

fn number(input: &Value, key: &str) -> Option<usize> {
    input[key]
        .as_f64()
        .filter(|v| *v >= 0.0)
        .map(|v| v as usize)
}

pub fn grep(input: Value, cwd: &str) -> Result<Value> {
    execute("Grep", input, cwd, None)
}

fn grep_one(input: Value, cwd: &str) -> Result<Value> {
    let pattern = input["pattern"]
        .as_str()
        .ok_or_else(|| anyhow!("pattern required"))?;
    let root = super::resolve_read_path(input["path"].as_str().unwrap_or(cwd), cwd)?;
    let root = Path::new(&root);
    anyhow::ensure!(root.exists(), "Path does not exist: {}", root.display());
    let mode = input["output_mode"]
        .as_str()
        .unwrap_or("files_with_matches")
        .to_owned();
    anyhow::ensure!(
        matches!(mode.as_str(), "content" | "files_with_matches" | "count"),
        "output_mode must be content, files_with_matches or count"
    );
    let context = number(&input, "context").or_else(|| number(&input, "-C"));
    let options = Options {
        before: number(&input, "-B").or(context).unwrap_or(0),
        after: number(&input, "-A").or(context).unwrap_or(0),
        line_numbers: input["-n"].as_bool().unwrap_or(true),
        only_matching: input["-o"].as_bool().unwrap_or(false),
        multiline: input["multiline"].as_bool().unwrap_or(false),
        mode,
    };
    let matcher = grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(input["-i"].as_bool().unwrap_or(false))
        .multi_line(true)
        .dot_matches_new_line(options.multiline)
        .build(pattern)?;
    let mut searcher = build_searcher(&options);

    let mut builder = walker(root);
    if let Some(glob) = input["glob"].as_str().filter(|g| !g.is_empty()) {
        let mut overrides = ignore::overrides::OverrideBuilder::new(root);
        for part in glob.split_whitespace() {
            overrides.add(part)?;
        }
        builder.overrides(overrides.build()?);
    }
    if let Some(kind) = input["type"].as_str().filter(|t| !t.is_empty()) {
        let mut types = ignore::types::TypesBuilder::new();
        types.add_defaults();
        types.select(kind);
        builder.types(
            types
                .build()
                .map_err(|error| anyhow!("Unknown file type {kind}: {error}"))?,
        );
    }
    let forward_slashes = super::uses_brush_shell();
    let mut hits: Vec<(PathBuf, Vec<String>, usize)> = Vec::new();
    for entry in builder.build().filter_map(|e| e.ok()) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let file = format_search_path(entry.path(), cwd, forward_slashes);
        let mut sink = GrepSink::new(&matcher, &file, &options);
        if searcher.search_path(&matcher, entry.path(), &mut sink).is_err() {
            continue;
        }
        if sink.count > 0 {
            hits.push((entry.path().to_path_buf(), sink.lines, sink.count));
        }
    }
    // Keep the originating path through pagination. Parsing a rendered context
    // line back into a filename is ambiguous (filenames can contain '-' or ':').
    if options.mode == "files_with_matches" {
        hits.sort_by_cached_key(|(p, _, _)| (std::cmp::Reverse(modified(p)), p.clone()));
    } else {
        hits.sort_by(|a, b| a.0.cmp(&b.0));
    }
    let skip = number(&input, "offset").unwrap_or(0);
    let head = number(&input, "head_limit").unwrap_or(DEFAULT_HEAD_LIMIT);
    let end = if head == 0 {
        usize::MAX
    } else {
        skip.saturating_add(head)
    };
    let num_files = hits.len();
    let mut total = 0usize;
    let mut page = Vec::new();
    let mut files = Vec::new();
    for (path, mut lines, count) in hits {
        let file = format_search_path(&path, cwd, forward_slashes);
        match options.mode.as_str() {
            "files_with_matches" => lines.push(file.clone()),
            "count" => lines.push(format!("{file}:{count}")),
            _ => {}
        }
        let start = total;
        total += lines.len();
        if start < end && total > skip && !lines.is_empty() {
            if options.mode != "count" {
                files.push(file);
            }
            page.extend(
                lines
                    .into_iter()
                    .take(end - start)
                    .skip(skip.saturating_sub(start)),
            );
        }
    }
    let truncated = skip.saturating_add(page.len()) < total;
    let mut content = if page.is_empty() {
        "No matches found".to_owned()
    } else {
        page.join("\n")
    };
    if truncated {
        content.push_str(&format!(
            "\n(Showing {} of {total} entries from offset {skip}; pass offset={} to continue.)",
            page.len(),
            skip + page.len()
        ));
    }
    Ok(
        json!({"mode": options.mode, "content": content, "files": files, "numFiles": num_files, "count": total, "truncated": truncated}),
    )
}

fn clip(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_owned();
    }
    format!(
        "{}… [line truncated]",
        line.chars().take(MAX_LINE_CHARS).collect::<String>()
    )
}

fn build_searcher(options: &Options) -> grep_searcher::Searcher {
    let want_context = options.mode == "content" && !options.only_matching;
    grep_searcher::SearcherBuilder::new()
        .binary_detection(grep_searcher::BinaryDetection::quit(b'\x00'))
        .line_number(true)
        .before_context(if want_context { options.before } else { 0 })
        .after_context(if want_context { options.after } else { 0 })
        .multi_line(options.multiline)
        .build()
}

fn trim_line_end(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

struct GrepSink<'a> {
    matcher: &'a grep_regex::RegexMatcher,
    file: &'a str,
    options: &'a Options,
    lines: Vec<String>,
    count: usize,
}

impl<'a> GrepSink<'a> {
    fn new(matcher: &'a grep_regex::RegexMatcher, file: &'a str, options: &'a Options) -> Self {
        Self {
            matcher,
            file,
            options,
            lines: Vec::new(),
            count: 0,
        }
    }

    fn format_line(&self, separator: char, line_number: u64, text: &str) -> String {
        let text = clip(text);
        if self.options.line_numbers {
            format!("{}{separator}{line_number}{separator}{text}", self.file)
        } else {
            format!("{}{separator}{text}", self.file)
        }
    }
}

impl grep_searcher::Sink for GrepSink<'_> {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &grep_searcher::SinkMatch<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        use grep_matcher::Matcher as _;

        if self.options.mode == "files_with_matches" {
            self.count = 1;
            return Ok(false);
        }

        let bytes = mat.bytes();
        let base_line = mat.line_number().unwrap_or(1);

        if self.options.mode == "count" {
            let mut found = 0usize;
            let _ = self.matcher.find_iter(bytes, |_| {
                found += 1;
                true
            });
            self.count += found.max(1);
            return Ok(true);
        }

        if self.options.only_matching {
            let _ = self.matcher.find_iter(bytes, |m| {
                self.count += 1;
                let slice = &bytes[m.start()..m.end()];
                if !slice.is_empty() {
                    let line_offset =
                        bytes[..m.start()].iter().filter(|&&b| b == b'\n').count() as u64;
                    let text = String::from_utf8_lossy(trim_line_end(slice));
                    self.lines.push(self.format_line(':', base_line + line_offset, &text));
                }
                true
            });
            return Ok(true);
        }

        self.count += 1;
        let trimmed = trim_line_end(bytes);
        for (idx, raw_line) in trimmed.split(|&b| b == b'\n').enumerate() {
            let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let text = String::from_utf8_lossy(raw_line);
            self.lines
                .push(self.format_line(':', base_line + idx as u64, &text));
        }
        Ok(true)
    }

    fn context(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        ctx: &grep_searcher::SinkContext<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        if self.options.mode != "content" || self.options.only_matching {
            return Ok(true);
        }
        let line_number = ctx.line_number().unwrap_or(1);
        let text = String::from_utf8_lossy(trim_line_end(ctx.bytes()));
        self.lines.push(self.format_line('-', line_number, &text));
        Ok(true)
    }

    fn context_break(
        &mut self,
        _searcher: &grep_searcher::Searcher,
    ) -> std::result::Result<bool, Self::Error> {
        if self.options.mode == "content"
            && !self.options.only_matching
            && (self.options.before > 0 || self.options.after > 0)
        {
            self.lines.push("--".to_owned());
        }
        Ok(true)
    }
}

/// Returns rendered content lines and the number of matches in one slice.
#[cfg(test)]
fn search_file(
    matcher: &grep_regex::RegexMatcher,
    content: &str,
    file: &str,
    options: &Options,
) -> (Vec<String>, usize) {
    let mut searcher = build_searcher(options);
    let mut sink = GrepSink::new(matcher, file, options);
    let _ = searcher.search_slice(matcher, content.as_bytes(), &mut sink);
    (sink.lines, sink.count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grep_reports_only_files_in_the_visible_context_page() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "pre-1-name.rs"] {
            std::fs::write(dir.path().join(name), "before\nmatch\n").unwrap();
        }
        let page = grep(
            json!({"pattern":"match", "output_mode":"content", "-n":false, "-B":1, "offset":2, "head_limit":1}),
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(page["content"], "pre-1-name.rs-before\n(Showing 1 of 4 entries from offset 2; pass offset=3 to continue.)");
        assert_eq!(page["files"], json!(["pre-1-name.rs"]));
    }

    #[test]
    fn grep_modes_filters_context_and_paging() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(
            root.join("src/a.rs"),
            "fn alpha() {}\nlet x = 1;\nfn beta() {}\n",
        )
        .unwrap();
        std::fs::write(root.join("b.py"), "def alpha():\n    pass\n").unwrap();
        std::fs::write(root.join("ignored.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(root.join(".git/config"), "fn alpha\n").unwrap();
        std::fs::write(root.join(".hidden.rs"), "fn alpha() {}\n").unwrap();
        let cwd = root.to_str().unwrap();
        let run = |input: Value| grep(input, cwd).unwrap();

        let files = run(json!({"pattern":"alpha"}));
        assert_eq!(files["numFiles"], 3, "{files}");
        let content = files["content"].as_str().unwrap();
        assert!(
            !content.contains("ignored.rs")
                && !content.contains(".git/")
                && content.contains(".hidden.rs")
        );

        assert_eq!(run(json!({"pattern":"alpha","type":"rust"}))["numFiles"], 2);
        assert_eq!(run(json!({"pattern":"alpha","glob":"*.py"}))["numFiles"], 1);
        assert_eq!(
            run(json!({"pattern":"ALPHA","-i":true,"glob":"*.py"}))["numFiles"],
            1
        );
        assert_eq!(
            run(json!({"pattern":"ALPHA","glob":"*.py"}))["content"],
            "No matches found"
        );

        let a = super::super::format_path(
            &Path::new("src").join("a.rs"),
            super::super::uses_brush_shell(),
        );
        let lines = run(json!({"pattern":"beta","output_mode":"content","-B":1,"path":"src"}));
        assert_eq!(
            lines["content"],
            format!("{a}-2-let x = 1;\n{a}:3:fn beta() {{}}")
        );
        let only = run(
            json!({"pattern":"fn \\w+","output_mode":"content","-o":true,"path":"src","-n":false}),
        );
        assert_eq!(only["content"], format!("{a}:fn alpha\n{a}:fn beta"));
        assert_eq!(only["files"], json!([a]));
        let page =
            run(json!({"pattern":"alpha", "output_mode":"content", "offset":1, "head_limit":1}));
        assert_eq!(page["files"], json!(["b.py"]));
        assert_eq!(
            run(json!({"pattern":"alpha", "output_mode":"count"}))["files"],
            json!([])
        );
        assert_eq!(
            run(json!({"pattern":"fn","output_mode":"count","path":"src"}))["content"],
            format!("{a}:2")
        );
        let multi = run(
            json!({"pattern":"alpha.*beta","multiline":true,"output_mode":"count","path":"src"}),
        );
        assert_eq!(multi["content"], format!("{a}:1"));

        let paged = run(
            json!({"pattern":"fn","output_mode":"content","path":"src","head_limit":1,"offset":1}),
        );
        assert!(
            paged["content"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{a}:3:fn beta"))
                && paged["truncated"] == false,
            "{paged}"
        );
        let first =
            run(json!({"pattern":"fn","output_mode":"content","path":"src","head_limit":1}));
        assert!(
            first["truncated"] == true && first["content"].as_str().unwrap().contains("offset=1")
        );
    }

    #[test]
    fn glob_respects_ignores_and_sorts_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::write(root.join("out/x.ts"), "").unwrap();
        std::fs::write(root.join("src/old.ts"), "").unwrap();
        std::fs::write(root.join("src/deep/new.ts"), "").unwrap();
        let old = std::fs::File::options()
            .write(true)
            .open(root.join("src/old.ts"))
            .unwrap();
        old.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
            .unwrap();
        let out = glob(json!({"pattern":"**/*.ts"}), root.to_str().unwrap()).unwrap();
        let expected = [
            Path::new("src").join("deep").join("new.ts"),
            Path::new("src").join("old.ts"),
        ]
        .map(|p| super::super::format_path(&p, super::super::uses_brush_shell()));
        assert_eq!(out["content"], expected.join("\n"));
        assert_eq!(out["files"], json!(expected));
        let scoped = glob(
            json!({"pattern":"*.ts","path":"src"}),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(scoped["content"], expected[1]);
        assert_eq!(
            glob(json!({"pattern":"*.md"}), root.to_str().unwrap()).unwrap()["content"],
            "No files found"
        );
    }

    #[test]
    fn glob_outside_cwd_keeps_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let outside = dir.path().join("project-cache");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let file = outside.join("result.txt");
        std::fs::write(&file, "").unwrap();
        super::super::path_scope::sync_scope_allowed(vec![outside.clone()], || {
            for path in [outside.as_path(), Path::new("../project-cache")] {
                let out = glob(
                    json!({"path":path,"pattern":"*.txt"}),
                    cwd.to_str().unwrap(),
                )
                .unwrap();
                let line = out["content"].as_str().unwrap();
                assert!(Path::new(line).is_absolute(), "{line}");
                assert_eq!(
                    dunce::canonicalize(line).unwrap(),
                    dunce::canonicalize(&file).unwrap()
                );
                assert_eq!(out["files"], json!([line]));
            }
        });
    }

    #[test]
    fn glob_supports_multiple_patterns_deduplicated_and_validates_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();

        let out = glob(
            json!({"patterns": ["**/*.rs", "*.toml", "src/*.rs"]}),
            root.to_str().unwrap(),
        )
        .unwrap();
        let files: Vec<&str> = out["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(files.len(), 2, "overlapping patterns must deduplicate: {out}");
        assert!(files.iter().any(|f| f.ends_with("lib.rs")));
        assert!(files.iter().any(|f| f.ends_with("Cargo.toml")));

        assert!(glob(json!({"patterns": []}), root.to_str().unwrap()).is_err());
        assert!(
            glob(
                json!({"pattern": "*.rs", "patterns": ["*.toml"]}),
                root.to_str().unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn forward_slash_formatting_converts_windows_separators() {
        let win_path = r"D:\code\project\HuLaSpark\test\BUG-001.md";
        assert_eq!(
            super::super::format_tool_path(win_path, true),
            "D:/code/project/HuLaSpark/test/BUG-001.md"
        );
        assert_eq!(super::super::format_tool_path(win_path, false), win_path);

        let matcher = grep_regex::RegexMatcher::new("needle").unwrap();
        let opts = Options {
            mode: "content".into(),
            before: 0,
            after: 0,
            line_numbers: true,
            only_matching: false,
            multiline: false,
        };
        let (lines, count) = search_file(
            &matcher,
            "first\nneedle here\n",
            &format_search_path(Path::new(r"src\sub\file.rs"), ".", true),
            &opts,
        );
        assert_eq!(count, 1);
        assert_eq!(lines, vec!["src/sub/file.rs:2:needle here"]);
    }
}
