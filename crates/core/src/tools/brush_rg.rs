//! In-process ripgrep (`rg`) builtin for `brush`, powered by ripgrep's official
//! `grep-regex`, `grep-searcher`, `grep-printer`, and `ignore` crates.
//!
//! Enforces the engine's read-path boundary (`path_scope::resolve_read_path`),
//! honors `.gitignore`, skips `.git` and binary files by default, and supports
//! stdin piping (`echo foo | rg foo`, `rg foo -`).

use anyhow::{anyhow, bail, Result};
use grep_printer::{JSONBuilder, StandardBuilder, SummaryBuilder, SummaryKind};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use ignore::WalkBuilder;
use std::path::{Path, PathBuf};

pub const COMMAND: &str = "rg";

pub(crate) const USAGE: &str = "\
Usage: rg [OPTIONS] PATTERN [PATH ...]
       rg [OPTIONS] -e PATTERN ... [PATH ...]
       rg [OPTIONS] --files [PATH ...]

Search files recursively using ripgrep (Rust regex syntax). Honors .gitignore
and skips .git and binary files by default.

Options:
  -e, --regexp <PATTERN>     Pattern to search for (repeatable)
  -F, --fixed-strings        Treat pattern as literal string
  -i, --ignore-case          Case-insensitive search
  -s, --case-sensitive       Case-sensitive search
  -S, --smart-case           Case-insensitive if pattern is all lowercase
  -w, --word-regexp          Only match whole words
  -x, --line-regexp          Only match whole lines
  -v, --invert-match         Select non-matching lines
  -U, --multiline            Enable matching across multiple lines
      --multiline-dotall     Make '.' match newlines in multiline mode
  -n, --line-number          Show 1-based line numbers (default)
  -N, --no-line-number       Suppress line numbers
  -H, --with-filename        Print file path for each match
  -I, --no-filename          Suppress file path prefix
      --heading              Group matches under file path heading
      --no-heading           Print file path on each line (default)
      --column               Show 1-based column numbers
      --vimgrep              Print each match on its own line with line:col
  -o, --only-matching        Print only the matched parts of a line
  -l, --files-with-matches   Print only paths with at least one match
      --files-without-match  Print only paths with no matches
  -c, --count                Print count of matching lines per file
      --count-matches        Print count of individual matches per file
  -q, --quiet                Do not print anything; exit 0 on match, 1 otherwise
      --json                 Print results in ripgrep JSON Lines format
      --files                Print each file that would be searched
  -m, --max-count <NUM>      Limit matches per file
  -A, --after-context <NUM>  Show NUM lines after each match
  -B, --before-context <NUM> Show NUM lines before each match
  -C, --context <NUM>        Show NUM lines before and after each match
  -g, --glob <GLOB>          Include/exclude files matching glob (repeatable, ! negates)
      --iglob <GLOB>         Case-insensitive glob filter (repeatable)
  -t, --type <TYPE>          Only search files matching TYPE (repeatable)
  -T, --type-not <TYPE>      Do not search files matching TYPE (repeatable)
      --type-list            Show all supported file types
  -., --hidden               Search hidden files and directories
      --no-ignore            Do not respect .gitignore / ignore files
  -u, --unrestricted         Reduce filtering (-u: no-ignore, -uu: +hidden, -uuu: +binary)
  -a, --text                 Search binary files as text
  -L, --follow               Follow symbolic links
  -d, --max-depth <NUM>      Maximum directory recursion depth
      --color <WHEN>         Accepted for compatibility (output is plain text)
  -h, --help                 Show this help message";

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Standard,
    FilesWithMatches,
    FilesWithoutMatch,
    Count,
    CountMatches,
    Json,
    Quiet,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseMode {
    Sensitive,
    Insensitive,
    Smart,
}

struct RgOptions {
    patterns: Vec<String>,
    paths: Vec<String>,
    fixed_strings: bool,
    case_mode: CaseMode,
    word: bool,
    line_regexp: bool,
    invert_match: bool,
    multiline: bool,
    multiline_dotall: bool,
    line_number: Option<bool>,
    with_filename: Option<bool>,
    heading: bool,
    column: bool,
    vimgrep: bool,
    only_matching: bool,
    output_mode: OutputMode,
    files_only: bool,
    type_list: bool,
    max_count: Option<u64>,
    before_context: usize,
    after_context: usize,
    globs: Vec<(String, bool)>, // (glob, case_insensitive)
    types: Vec<String>,
    types_not: Vec<String>,
    hidden: bool,
    no_ignore: bool,
    search_binary: bool,
    follow: bool,
    max_depth: Option<usize>,
    show_help: bool,
}

impl Default for RgOptions {
    fn default() -> Self {
        Self {
            patterns: Vec::new(),
            paths: Vec::new(),
            fixed_strings: false,
            case_mode: CaseMode::Sensitive,
            word: false,
            line_regexp: false,
            invert_match: false,
            multiline: false,
            multiline_dotall: false,
            line_number: None,
            with_filename: None,
            heading: false,
            column: false,
            vimgrep: false,
            only_matching: false,
            output_mode: OutputMode::Standard,
            files_only: false,
            type_list: false,
            max_count: None,
            before_context: 0,
            after_context: 0,
            globs: Vec::new(),
            types: Vec::new(),
            types_not: Vec::new(),
            hidden: false,
            no_ignore: false,
            search_binary: false,
            follow: false,
            max_depth: None,
            show_help: false,
        }
    }
}

/// Expands clustered short options like `-in`, `-uu`, `-C3`, `-rn` into single flags.
fn expand_short_clusters(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.push(arg.clone());
            out.extend(iter.cloned());
            break;
        }
        if !arg.starts_with('-') || arg.starts_with("--") || arg.len() <= 2 {
            out.push(arg.clone());
            continue;
        }
        let chars: Vec<char> = arg[1..].chars().collect();
        let mut expanded = Vec::new();
        let mut idx = 0;
        let mut ok = true;
        while idx < chars.len() {
            let c = chars[idx];
            if matches!(c, 'e' | 'g' | 't' | 'T' | 'A' | 'B' | 'C' | 'm' | 'd') {
                expanded.push(format!("-{c}"));
                let rest: String = chars[idx + 1..].iter().collect();
                if !rest.is_empty() {
                    expanded.push(rest);
                }
                idx = chars.len();
            } else if matches!(
                c,
                'F' | 'i'
                    | 's'
                    | 'S'
                    | 'w'
                    | 'x'
                    | 'v'
                    | 'U'
                    | 'n'
                    | 'N'
                    | 'H'
                    | 'I'
                    | 'o'
                    | 'l'
                    | 'c'
                    | 'q'
                    | '.'
                    | 'u'
                    | 'a'
                    | 'L'
                    | 'h'
                    | 'r'
                    | 'R'
                    | 'E'
            ) {
                expanded.push(format!("-{c}"));
                idx += 1;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            out.extend(expanded);
        } else {
            out.push(arg.clone());
        }
    }
    out
}

fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    if let Some((_, val)) = args[*index].split_once('=') {
        return Ok(val.to_owned());
    }
    let next = *index + 1;
    let Some(val) = args.get(next) else {
        bail!("missing value for {flag}");
    };
    *index = next;
    Ok(val.clone())
}

fn parse_usize(args: &[String], index: &mut usize, flag: &str) -> Result<usize> {
    let raw = take_value(args, index, flag)?;
    raw.parse::<usize>()
        .map_err(|_| anyhow!("invalid integer for {flag}: {raw}"))
}

fn parse_args(raw_args: &[String]) -> Result<RgOptions> {
    let args = expand_short_clusters(raw_args);
    let mut opts = RgOptions::default();
    let mut positional = Vec::new();
    let mut unrestricted: u8 = 0;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            positional.extend(args[i + 1..].iter().cloned());
            break;
        } else if arg == "-" {
            positional.push("-".to_owned());
        } else if matches!(arg, "-h" | "--help") {
            opts.show_help = true;
            return Ok(opts);
        } else if arg == "-e" || arg == "--regexp" || arg.starts_with("--regexp=") {
            opts.patterns.push(take_value(&args, &mut i, "-e")?);
        } else if matches!(arg, "-F" | "--fixed-strings") {
            opts.fixed_strings = true;
        } else if matches!(arg, "-i" | "--ignore-case") {
            opts.case_mode = CaseMode::Insensitive;
        } else if matches!(arg, "-s" | "--case-sensitive") {
            opts.case_mode = CaseMode::Sensitive;
        } else if matches!(arg, "-S" | "--smart-case") {
            opts.case_mode = CaseMode::Smart;
        } else if matches!(arg, "-w" | "--word-regexp") {
            opts.word = true;
        } else if matches!(arg, "-x" | "--line-regexp") {
            opts.line_regexp = true;
        } else if matches!(arg, "-v" | "--invert-match") {
            opts.invert_match = true;
        } else if matches!(arg, "-U" | "--multiline") {
            opts.multiline = true;
        } else if arg == "--multiline-dotall" {
            opts.multiline = true;
            opts.multiline_dotall = true;
        } else if matches!(arg, "-n" | "--line-number") {
            opts.line_number = Some(true);
        } else if matches!(arg, "-N" | "--no-line-number") {
            opts.line_number = Some(false);
        } else if matches!(arg, "-H" | "--with-filename") {
            opts.with_filename = Some(true);
        } else if matches!(arg, "-I" | "--no-filename") {
            opts.with_filename = Some(false);
        } else if arg == "--heading" {
            opts.heading = true;
        } else if arg == "--no-heading" {
            opts.heading = false;
        } else if arg == "--column" {
            opts.column = true;
        } else if arg == "--vimgrep" {
            opts.vimgrep = true;
            opts.column = true;
            opts.line_number = Some(true);
            opts.with_filename = Some(true);
            opts.heading = false;
        } else if matches!(arg, "-o" | "--only-matching") {
            opts.only_matching = true;
        } else if matches!(arg, "-l" | "--files-with-matches") {
            opts.output_mode = OutputMode::FilesWithMatches;
        } else if arg == "--files-without-match" {
            opts.output_mode = OutputMode::FilesWithoutMatch;
        } else if matches!(arg, "-c" | "--count") {
            opts.output_mode = OutputMode::Count;
        } else if arg == "--count-matches" {
            opts.output_mode = OutputMode::CountMatches;
        } else if matches!(arg, "-q" | "--quiet") {
            opts.output_mode = OutputMode::Quiet;
        } else if arg == "--json" {
            opts.output_mode = OutputMode::Json;
        } else if arg == "--files" {
            opts.files_only = true;
        } else if arg == "--type-list" {
            opts.type_list = true;
        } else if arg == "-m" || arg == "--max-count" || arg.starts_with("--max-count=") {
            opts.max_count = Some(parse_usize(&args, &mut i, "--max-count")? as u64);
        } else if arg == "-A" || arg == "--after-context" || arg.starts_with("--after-context=") {
            opts.after_context = parse_usize(&args, &mut i, "-A")?;
        } else if arg == "-B" || arg == "--before-context" || arg.starts_with("--before-context=") {
            opts.before_context = parse_usize(&args, &mut i, "-B")?;
        } else if arg == "-C" || arg == "--context" || arg.starts_with("--context=") {
            let n = parse_usize(&args, &mut i, "-C")?;
            opts.before_context = n;
            opts.after_context = n;
        } else if arg == "-g" || arg == "--glob" || arg.starts_with("--glob=") {
            opts.globs.push((take_value(&args, &mut i, "--glob")?, false));
        } else if arg == "--iglob" || arg.starts_with("--iglob=") {
            opts.globs.push((take_value(&args, &mut i, "--iglob")?, true));
        } else if arg == "-t" || arg == "--type" || arg.starts_with("--type=") {
            opts.types.push(take_value(&args, &mut i, "--type")?);
        } else if arg == "-T" || arg == "--type-not" || arg.starts_with("--type-not=") {
            opts.types_not.push(take_value(&args, &mut i, "--type-not")?);
        } else if matches!(arg, "-." | "--hidden") {
            opts.hidden = true;
        } else if arg == "--no-ignore" {
            opts.no_ignore = true;
        } else if matches!(arg, "-u" | "--unrestricted") {
            unrestricted = unrestricted.saturating_add(1);
        } else if matches!(arg, "-a" | "--text") {
            opts.search_binary = true;
        } else if matches!(arg, "-L" | "--follow") {
            opts.follow = true;
        } else if arg == "-d" || arg == "--max-depth" || arg.starts_with("--max-depth=") {
            opts.max_depth = Some(parse_usize(&args, &mut i, "--max-depth")?);
        } else if arg == "--color" || arg.starts_with("--color=") {
            let _ = take_value(&args, &mut i, "--color")?;
        } else if matches!(arg, "-r" | "-R" | "-E" | "--no-messages") {
            // Accepted no-ops: rg is already recursive and uses Rust regex.
        } else if arg.starts_with('-') {
            bail!("unknown option: {arg}\nRun `rg --help` for usage.");
        } else {
            positional.push(arg.to_owned());
        }
        i += 1;
    }

    if unrestricted >= 1 {
        opts.no_ignore = true;
    }
    if unrestricted >= 2 {
        opts.hidden = true;
    }
    if unrestricted >= 3 {
        opts.search_binary = true;
    }

    if !opts.files_only && !opts.type_list && opts.patterns.is_empty() {
        if positional.is_empty() {
            bail!("pattern required\nRun `rg --help` for usage.");
        }
        opts.patterns.push(positional.remove(0));
    }
    opts.paths = positional;
    Ok(opts)
}

fn format_display_path(path: &Path, cwd: &Path) -> PathBuf {
    let rel = path.strip_prefix(cwd).unwrap_or(path);
    PathBuf::from(super::format_path(rel, true))
}

fn build_walker(root: &Path, opts: &RgOptions) -> Result<WalkBuilder> {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!opts.hidden)
        .require_git(false)
        .follow_links(opts.follow)
        .max_depth(opts.max_depth)
        .filter_entry(|entry| entry.file_name() != ".git");
    if opts.no_ignore {
        builder
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false);
    }
    if !opts.globs.is_empty() {
        let mut overrides = OverrideBuilder::new(root);
        for (glob, case_insensitive) in &opts.globs {
            if *case_insensitive {
                overrides.case_insensitive(true)?;
            } else {
                overrides.case_insensitive(false)?;
            }
            overrides.add(glob)?;
        }
        builder.overrides(overrides.build()?);
    }
    if !opts.types.is_empty() || !opts.types_not.is_empty() {
        let mut types = TypesBuilder::new();
        types.add_defaults();
        for t in &opts.types {
            types.select(t);
        }
        for t in &opts.types_not {
            types.negate(t);
        }
        builder.types(types.build().map_err(|e| anyhow!("invalid --type: {e}"))?);
    }
    Ok(builder)
}

/// Runs `rg` and returns `(stdout, stderr, exit_code)` where exit code is
/// `0` on match, `1` on no match, and `2` on error (ripgrep convention).
pub fn run(
    args: &[String],
    cwd: &str,
    stdin_is_piped: bool,
    read_stdin: impl FnOnce() -> Result<Vec<u8>>,
) -> (String, String, i32) {
    match run_inner(args, cwd, stdin_is_piped, read_stdin) {
        Ok((stdout, stderr, code)) => (stdout, stderr, code),
        Err(err) => (String::new(), format!("rg: {err:#}\n"), 2),
    }
}

fn run_inner(
    args: &[String],
    cwd: &str,
    stdin_is_piped: bool,
    read_stdin: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<(String, String, i32)> {
    let opts = parse_args(args)?;
    if opts.show_help {
        return Ok((format!("{USAGE}\n"), String::new(), 0));
    }
    if opts.type_list {
        let mut types = TypesBuilder::new();
        types.add_defaults();
        let built = types.build()?;
        let mut out = String::new();
        for def in built.definitions() {
            out.push_str(&format!("{}: {}\n", def.name(), def.globs().join(", ")));
        }
        return Ok((out, String::new(), 0));
    }

    let cwd_path = Path::new(cwd);

    if opts.files_only {
        let roots: Vec<String> = if opts.paths.is_empty() {
            vec![cwd.to_owned()]
        } else {
            opts.paths.clone()
        };
        let mut files = Vec::new();
        for raw in &roots {
            let resolved = super::resolve_read_path(raw, cwd)?;
            let path = Path::new(&resolved);
            anyhow::ensure!(path.exists(), "Path does not exist: {raw}");
            for entry in build_walker(path, &opts)?.build().filter_map(|e| e.ok()) {
                if entry.file_type().is_some_and(|t| t.is_file()) {
                    files.push(format_display_path(entry.path(), cwd_path));
                }
            }
        }
        files.sort();
        let mut out = String::new();
        for f in &files {
            out.push_str(&f.to_string_lossy());
            out.push('\n');
        }
        let code = if files.is_empty() { 1 } else { 0 };
        return Ok((out, String::new(), code));
    }

    let mut matcher_builder = RegexMatcherBuilder::new();
    matcher_builder
        .fixed_strings(opts.fixed_strings)
        .word(opts.word)
        .line_terminator(if opts.multiline { None } else { Some(b'\n') })
        .multi_line(true)
        .dot_matches_new_line(opts.multiline_dotall);
    if opts.line_regexp {
        matcher_builder.whole_line(true);
    }
    match opts.case_mode {
        CaseMode::Sensitive => {
            matcher_builder.case_insensitive(false);
        }
        CaseMode::Insensitive => {
            matcher_builder.case_insensitive(true);
        }
        CaseMode::Smart => {
            matcher_builder.case_smart(true);
        }
    }
    let matcher = if opts.patterns.len() == 1 {
        matcher_builder.build(&opts.patterns[0])?
    } else {
        matcher_builder.build_many(&opts.patterns)?
    };

    let search_stdin =
        (opts.paths.is_empty() && stdin_is_piped) || opts.paths.iter().any(|p| p == "-");

    // Collect files to search (sorted for deterministic output).
    let mut targets: Vec<(Option<PathBuf>, PathBuf)> = Vec::new(); // (fs_path, display_path)
    let mut stderr = String::new();
    let mut had_error = false;

    if search_stdin && opts.paths.is_empty() {
        targets.push((None, PathBuf::from("<stdin>")));
    } else {
        let search_paths: Vec<String> = if opts.paths.is_empty() {
            vec![cwd.to_owned()]
        } else {
            opts.paths.clone()
        };
        for raw in &search_paths {
            if raw == "-" {
                targets.push((None, PathBuf::from("<stdin>")));
                continue;
            }
            let resolved = match super::resolve_read_path(raw, cwd) {
                Ok(p) => p,
                Err(err) => {
                    stderr.push_str(&format!("rg: {raw}: {err}\n"));
                    had_error = true;
                    continue;
                }
            };
            let path = PathBuf::from(&resolved);
            if !path.exists() {
                stderr.push_str(&format!("rg: {raw}: No such file or directory\n"));
                had_error = true;
                continue;
            }
            if path.is_file() {
                let display = format_display_path(&path, cwd_path);
                targets.push((Some(path), display));
            } else {
                let mut walked = Vec::new();
                for entry in build_walker(&path, &opts)?.build().filter_map(|e| e.ok()) {
                    if entry.file_type().is_some_and(|t| t.is_file()) {
                        let p = entry.path().to_path_buf();
                        let display = format_display_path(&p, cwd_path);
                        walked.push((Some(p), display));
                    }
                }
                walked.sort_by(|a, b| a.1.cmp(&b.1));
                targets.extend(walked);
            }
        }
    }

    let multiple_targets =
        targets.len() > 1 || opts.paths.iter().any(|p| p != "-" && Path::new(p).is_dir()) || opts.paths.is_empty();
    let show_path = opts.with_filename.unwrap_or(multiple_targets && !(targets.len() == 1 && targets[0].0.is_none()));
    let show_line_number = opts.line_number.unwrap_or(true);

    let mut searcher_builder = SearcherBuilder::new();
    searcher_builder
        .line_number(show_line_number)
        .invert_match(opts.invert_match)
        .multi_line(opts.multiline)
        .before_context(if opts.output_mode == OutputMode::Standard {
            opts.before_context
        } else {
            0
        })
        .after_context(if opts.output_mode == OutputMode::Standard {
            opts.after_context
        } else {
            0
        });
    if !opts.search_binary {
        searcher_builder.binary_detection(BinaryDetection::quit(b'\x00'));
    }
    if let Some(max) = opts.max_count {
        searcher_builder.max_matches(Some(max));
    }
    let mut searcher = searcher_builder.build();

    let mut stdin_bytes: Option<Vec<u8>> = None;
    let mut read_stdin = Some(read_stdin);
    let mut stdout_buf: Vec<u8> = Vec::new();
    let mut matched_any = false;

    fn search_target<S: grep_searcher::Sink<Error = std::io::Error>>(
        searcher: &mut grep_searcher::Searcher,
        matcher: &grep_regex::RegexMatcher,
        fs_path: &Option<PathBuf>,
        stdin_bytes: &mut Option<Vec<u8>>,
        read_stdin: &mut Option<impl FnOnce() -> Result<Vec<u8>>>,
        sink: &mut S,
    ) -> std::io::Result<()> {
        match fs_path {
            Some(path) => searcher.search_path(matcher, path, sink),
            None => {
                if stdin_bytes.is_none() {
                    let data = match read_stdin.take() {
                        Some(reader) => reader().map_err(std::io::Error::other)?,
                        None => Vec::new(),
                    };
                    *stdin_bytes = Some(data);
                }
                searcher.search_slice(matcher, stdin_bytes.as_deref().unwrap_or(&[]), sink)
            }
        }
    }

    for (fs_path, display_path) in &targets {
        if opts.output_mode == OutputMode::Quiet && matched_any {
            break;
        }

        let result = match opts.output_mode {
            OutputMode::Standard => {
                let mut printer = StandardBuilder::new()
                    .path(show_path)
                    .heading(opts.heading)
                    .column(opts.column)
                    .per_match(opts.vimgrep)
                    .only_matching(opts.only_matching)
                    .build_no_color(&mut stdout_buf);
                let mut sink = if show_path {
                    printer.sink_with_path(&matcher, display_path)
                } else {
                    printer.sink(&matcher)
                };
                let res = search_target(
                    &mut searcher,
                    &matcher,
                    fs_path,
                    &mut stdin_bytes,
                    &mut read_stdin,
                    &mut sink,
                );
                if sink.has_match() {
                    matched_any = true;
                }
                res
            }
            OutputMode::FilesWithMatches
            | OutputMode::FilesWithoutMatch
            | OutputMode::Count
            | OutputMode::CountMatches
            | OutputMode::Quiet => {
                let kind = match opts.output_mode {
                    OutputMode::FilesWithMatches => SummaryKind::PathWithMatch,
                    OutputMode::FilesWithoutMatch => SummaryKind::PathWithoutMatch,
                    OutputMode::Count => SummaryKind::Count,
                    OutputMode::CountMatches => SummaryKind::CountMatches,
                    OutputMode::Quiet => SummaryKind::Quiet,
                    _ => unreachable!(),
                };
                let mut printer = SummaryBuilder::new()
                    .kind(kind)
                    .path(show_path || matches!(kind, SummaryKind::PathWithMatch | SummaryKind::PathWithoutMatch))
                    .build_no_color(&mut stdout_buf);
                let mut sink = printer.sink_with_path(&matcher, display_path);
                let res = search_target(
                    &mut searcher,
                    &matcher,
                    fs_path,
                    &mut stdin_bytes,
                    &mut read_stdin,
                    &mut sink,
                );
                if sink.has_match() {
                    matched_any = true;
                }
                res
            }
            OutputMode::Json => {
                let mut printer = JSONBuilder::new().build(&mut stdout_buf);
                let mut sink = if fs_path.is_some() {
                    printer.sink_with_path(&matcher, display_path)
                } else {
                    printer.sink(&matcher)
                };
                let res = search_target(
                    &mut searcher,
                    &matcher,
                    fs_path,
                    &mut stdin_bytes,
                    &mut read_stdin,
                    &mut sink,
                );
                if sink.has_match() {
                    matched_any = true;
                }
                res
            }
        };

        if let Err(err) = result {
            stderr.push_str(&format!("rg: {}: {err}\n", display_path.display()));
            had_error = true;
        }
    }

    let stdout = String::from_utf8_lossy(&stdout_buf).into_owned();
    let code = if had_error && !matched_any {
        2
    } else if matched_any {
        0
    } else {
        1
    };
    Ok((stdout, stderr, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn rg_searches_files_respects_gitignore_and_flags() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(root.join("a.rs"), "fn alpha() {}\nlet marker = 42;\nfn beta() {}\n").unwrap();
        std::fs::write(root.join("b.py"), "def alpha():\n    pass\n").unwrap();
        std::fs::write(root.join("ignored.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(root.join(".hidden.rs"), "fn alpha() {}\n").unwrap();
        let cwd = root.to_str().unwrap();

        // Respects .gitignore and skips hidden by default (standard rg behavior).
        let (out, err, code) = run(&args(&["alpha"]), cwd, false, || Ok(Vec::new()));
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("a.rs:1:fn alpha() {}"), "{out}");
        assert!(out.contains("b.py:1:def alpha():"), "{out}");
        assert!(!out.contains("ignored.rs"), "{out}");
        assert!(!out.contains(".hidden.rs"), "{out}");

        // --hidden includes hidden files; --no-ignore includes ignored files.
        let (out, _, code) = run(&args(&["--hidden", "alpha"]), cwd, false, || Ok(Vec::new()));
        assert_eq!(code, 0);
        assert!(out.contains(".hidden.rs"), "{out}");
        let (out, _, code) = run(&args(&["-uu", "alpha"]), cwd, false, || Ok(Vec::new()));
        assert_eq!(code, 0);
        assert!(out.contains("ignored.rs") && out.contains(".hidden.rs"), "{out}");

        // -l, -c, -v, -i, -F, -w, -C, --glob, --type, --files.
        let (out, _, code) = run(&args(&["-l", "--type", "py", "alpha"]), cwd, false, || Ok(Vec::new()));
        assert_eq!((code, out.trim()), (0, "b.py"));
        let (out, _, code) = run(&args(&["-c", "fn", "a.rs"]), cwd, false, || Ok(Vec::new()));
        assert_eq!((code, out.trim()), (0, "2"));
        let (out, _, code) = run(&args(&["-v", "fn", "a.rs"]), cwd, false, || Ok(Vec::new()));
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "2:let marker = 42;");
        let (out, _, code) = run(&args(&["-i", "MARKER", "-g", "*.rs"]), cwd, false, || Ok(Vec::new()));
        assert_eq!(code, 0);
        assert!(out.contains("a.rs:2:let marker = 42;"), "{out}");
        let (out, _, code) = run(&args(&["-w", "mark", "a.rs"]), cwd, false, || Ok(Vec::new()));
        assert_eq!((code, out.as_str()), (1, ""));
        let (out, _, code) = run(&args(&["--files", "-g", "*.py"]), cwd, false, || Ok(Vec::new()));
        assert_eq!((code, out.trim()), (0, "b.py"));
    }

    #[test]
    fn rg_searches_piped_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let (out, err, code) = run(&args(&["needle"]), cwd, true, || {
            Ok(b"first line\nfound needle here\nlast line\n".to_vec())
        });
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out.trim(), "2:found needle here");
    }
}
