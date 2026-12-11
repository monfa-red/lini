use clap::{Args, Parser, Subcommand, error::ErrorKind};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "lini",
    version,
    about = "Compile Lini diagrams to SVG",
    long_about = None,
    disable_help_flag = false,
    args_conflicts_with_subcommands = true,
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// The default (no-subcommand) invocation: compile a file to SVG.
    #[command(flatten)]
    compile: Option<CompileArgs>,
}

#[derive(Subcommand)]
enum Command {
    /// Reformat a file to canonical style in place
    Fmt {
        /// Input .lini file (use '-' for stdin → stdout)
        input: String,
        /// Exit 1 if reformatting would change the file. Write nothing.
        #[arg(long = "check")]
        check: bool,
        /// Print formatted output to stdout instead of rewriting.
        #[arg(long = "stdout")]
        stdout: bool,
    },
    /// Serve a live preview (a file) or the playground (a directory)
    Serve {
        /// A .lini file (live-reload preview) or a directory (playground);
        /// omitted → the current directory.
        path: Option<String>,
        /// Address to listen on (default 127.0.0.1). `0.0.0.0` reaches the
        /// server from outside a container — and lets anyone who can reach
        /// it edit the playground's files.
        #[arg(long = "host", default_value = "127.0.0.1")]
        host: String,
        /// Port to bind (default 7700).
        #[arg(long = "port", default_value_t = 7700)]
        port: u16,
        /// Bake CSS variables and outline text (for non-browser renderers).
        #[arg(long = "static")]
        static_mode: bool,
        /// A theme for every served compile: a built-in name, a CSS file of
        /// `--lini-*` overrides, or a light/dark pair. See `lini theme`.
        #[arg(long = "theme", value_name = "NAME|FILE|A/B")]
        theme: Option<String>,
    },
    /// Print a file lowered to primitives + .lini-* classes
    Desugar {
        /// Input .lini file (use '-' for stdin)
        input: String,
    },
    /// Print a file as syntax-highlighted HTML — <span class="lini-tok-*"> runs
    Highlight {
        /// Input .lini file (use '-' for stdin); omitted with --css.
        input: Option<String>,
        /// Print the token palette those spans wear, as a CSS file, instead.
        #[arg(long = "css")]
        css: bool,
    },
    /// List the built-in themes, or print one as a --lini-* CSS file
    Theme {
        /// A theme name to print; omitted → list them all.
        name: Option<String>,
    },
}

#[derive(Args)]
struct CompileArgs {
    /// Input .lini file (use '-' for stdin)
    input: String,

    /// Output path (default: stdout)
    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,

    /// Output wrapper: `svg` (default) or `html`.
    #[arg(long = "format", default_value = "svg")]
    format: String,

    /// Inline `var()`s as literals **and** outline text to paths —
    /// self-contained for any renderer (resvg, librsvg, raster converters).
    #[arg(long = "static")]
    static_mode: bool,

    /// Embed the used bundled font family × weights as base64 `@font-face` —
    /// browser-only (resvg/librsvg ignore `@font-face`).
    #[arg(long = "embed-font")]
    embed_font: bool,

    /// Run the full compile but write nothing — every error and warning
    /// the compile would report, without the SVG.
    #[arg(long = "check")]
    check: bool,

    /// Emit diagnostics as a JSON document (stable codes, spans, and
    /// machine-applicable fixes) instead of SVG — the tooling/LSP form
    /// [SPEC 20/21]. Exit 1 if any error-level diagnostic fired.
    #[arg(long = "json")]
    json: bool,

    /// A theme: a built-in name (`dark`, `high-contrast`, …), a CSS file of `--lini-*`
    /// overrides, or a light/dark pair (`light/dark`). See `lini theme`.
    #[arg(long = "theme", value_name = "NAME|FILE|A/B")]
    theme: Option<String>,

    /// Recompile on every change to the input file. Requires `-o`.
    #[arg(long = "watch", requires = "output")]
    watch: bool,

    /// Read nothing from disk but the input: a local `|image|` path errors
    /// and `--theme` takes a built-in only. For compiling source you did not
    /// write (a rendering service).
    #[arg(long = "no-fs")]
    no_fs: bool,

    /// Suppress lint warnings.
    #[arg(long = "no-warn", conflicts_with = "strict")]
    no_warn: bool,

    /// Treat lint warnings as errors. Useful for CI.
    #[arg(long = "strict")]
    strict: bool,
}

fn main() -> ExitCode {
    let parsed = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            // clap prints help/version to stdout and errors to stderr itself.
            let _ = e.print();
            return match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::SUCCESS,
                _ => ExitCode::from(3),
            };
        }
    };
    let cli = match parsed.command {
        Some(Command::Fmt {
            input,
            check,
            stdout,
        }) => return run_fmt(&input, check, stdout),
        Some(Command::Serve {
            path,
            host,
            port,
            static_mode,
            theme,
        }) => return run_serve(path, &host, port, static_mode, theme.as_deref()),
        Some(Command::Desugar { input }) => return run_desugar(&input),
        Some(Command::Highlight { input, css }) => return run_highlight(input.as_deref(), css),
        Some(Command::Theme { name }) => return run_theme(name.as_deref()),
        None => match parsed.compile {
            Some(c) => c,
            None => {
                eprintln!("error: an input file (or a subcommand) is required — see 'lini --help'");
                return ExitCode::from(3);
            }
        },
    };

    // The two font flags need the subset bytes — the default-on `font`
    // feature [SPEC 20]. Name-only output never does.
    if (cli.static_mode || cli.embed_font) && !lini::font_support() {
        eprintln!(
            "error: --static and --embed-font need the bundled fonts — rebuild with the `font` feature (on by default)"
        );
        return ExitCode::from(3);
    }

    let format = match cli.format.as_str() {
        "svg" => lini::OutputFormat::Svg,
        "html" => lini::OutputFormat::Html,
        other => {
            eprintln!("error: invalid --format '{}' (expected svg|html)", other);
            return ExitCode::from(3);
        }
    };
    // Resolve `--theme` (a built-in name, a light/dark pair, or a file) to the
    // `--lini-*` CSS the resolver layers over the defaults.
    let theme_css = match &cli.theme {
        Some(arg) => match theme_css_for(arg, !cli.no_fs) {
            Ok(css) => Some(css),
            Err(code) => return code,
        },
        None => None,
    };

    // Local image paths resolve against the source file's directory [SPEC 7];
    // stdin has none. A plain CLI compile is unbounded — no asset root [SPEC 20].
    let base_dir = (cli.input != "-")
        .then(|| Path::new(&cli.input).parent().map(Path::to_path_buf))
        .flatten();

    let opts = lini::Options {
        static_mode: cli.static_mode,
        embed_font: cli.embed_font,
        format,
        theme_css,
        base_dir,
        no_fs: cli.no_fs,
        ..Default::default()
    };
    let build = Build {
        form: if cli.json {
            Form::Json
        } else if cli.check {
            Form::Check
        } else {
            Form::Svg
        },
        output: cli.output,
        no_warn: cli.no_warn,
        strict: cli.strict,
    };

    if cli.watch {
        if cli.input == "-" {
            eprintln!("error: --watch cannot read from stdin");
            return ExitCode::from(3);
        }
        return watch_loop(Path::new(&cli.input), &opts, &build);
    }

    let (filename, source) = match cli.input.as_str() {
        "-" => {
            let mut buf = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("error: failed to read stdin: {}", e);
                return ExitCode::from(2);
            }
            ("<stdin>".to_string(), buf)
        }
        path => match std::fs::read_to_string(path) {
            Ok(s) => (path.to_string(), s),
            Err(e) => {
                eprintln!("error: {}: {}", path, e);
                return ExitCode::from(2);
            }
        },
    };
    ExitCode::from(build.run(&source, &filename, &opts))
}

/// What a compile emits: the SVG, nothing (`--check`), or the diagnostics as
/// JSON. All three run the same passes, so they agree on what a file is worth.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Svg,
    Check,
    Json,
}

/// One build of one source — the default invocation and each `--watch` turn.
/// The CLI contract lives here alone [SPEC 20]: an error is exit 1, a warning
/// prints (unless `--no-warn`) and is exit 1 under `--strict`, I/O is exit 2.
struct Build {
    form: Form,
    output: Option<PathBuf>,
    no_warn: bool,
    strict: bool,
}

impl Build {
    fn run(&self, source: &str, filename: &str, opts: &lini::Options) -> u8 {
        if self.form == Form::Json {
            let (doc, worst) = lini::diagnostics_json(source, opts, filename);
            print!("{}", doc);
            return self.exit_for(worst);
        }
        let result = match self.form {
            Form::Check => lini::check_with(source, opts).map(|diags| (None, diags)),
            _ => lini::compile_str_checked(source, opts).map(|(svg, diags)| (Some(svg), diags)),
        };
        let (svg, diags) = match result {
            Ok(built) => built,
            Err(e) => {
                eprintln!("{}", e.display_with_source(source, filename));
                return 1;
            }
        };
        if !self.no_warn {
            for d in &diags {
                eprintln!("{}", d.display_with_source(source, filename));
            }
        }
        if let Some(svg) = svg {
            match &self.output {
                Some(path) => {
                    if let Err(e) = std::fs::write(path, svg.as_bytes()) {
                        eprintln!("error: write {}: {}", path.display(), e);
                        return 2;
                    }
                }
                None => print!("{}", svg),
            }
        }
        self.exit_for(lini::Level::worst(&diags))
    }

    fn exit_for(&self, worst: Option<lini::Level>) -> u8 {
        match worst {
            Some(lini::Level::Error) => 1,
            Some(lini::Level::Warning) if self.strict => 1,
            _ => 0,
        }
    }
}

fn watch_loop(input: &Path, opts: &lini::Options, build: &Build) -> ExitCode {
    let output = build
        .output
        .as_deref()
        .expect("clap enforces -o with --watch");
    eprintln!("watching {} → {}", input.display(), output.display());
    let mut last_signature = None;
    loop {
        let signature = std::fs::metadata(input)
            .and_then(|m| m.modified())
            .ok()
            .map(|t| (t, std::fs::metadata(input).map(|m| m.len()).unwrap_or(0)));

        if signature != last_signature {
            last_signature = signature;
            recompile(input, opts, build);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn run_serve(
    input: Option<String>,
    host: &str,
    port: u16,
    static_mode: bool,
    theme: Option<&str>,
) -> ExitCode {
    let target = match input {
        Some(p) => {
            let path = PathBuf::from(&p);
            if !path.exists() {
                eprintln!("error: {}: no such file or directory", path.display());
                return ExitCode::from(2);
            }
            if path.is_dir() {
                lini::ServeTarget::Dir(path)
            } else {
                lini::ServeTarget::File(path)
            }
        }
        None => {
            lini::ServeTarget::Dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        }
    };
    // The served compiles carry the theme exactly as a `lini --theme` compile
    // does — one apply path, so the preview shows what the file will ship as.
    let theme_css = match theme {
        Some(arg) => match theme_css_for(arg, true) {
            Ok(css) => Some(css),
            Err(code) => return code,
        },
        None => None,
    };
    let opts = lini::Options {
        static_mode,
        theme_css,
        ..Default::default()
    };
    match lini::serve(target, host, port, opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}
fn run_fmt(input_arg: &str, check: bool, to_stdout: bool) -> ExitCode {
    let (filename, source) = match read_input(input_arg) {
        Ok(fs) => fs,
        Err(code) => return code,
    };

    let formatted = match lini::format_source(&source) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}", e.display_with_source(&source, &filename));
            return ExitCode::from(1);
        }
    };

    if check {
        if formatted == source {
            return ExitCode::SUCCESS;
        }
        eprintln!("{}: would reformat", filename);
        return ExitCode::from(1);
    }

    if input_arg == "-" || to_stdout {
        print!("{}", formatted);
    } else if formatted != source
        && let Err(e) = std::fs::write(input_arg, formatted.as_bytes())
    {
        eprintln!("error: write {}: {}", input_arg, e);
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

/// Read a subcommand's input file — `-` is stdin (named `<stdin>` in errors).
fn read_input(input_arg: &str) -> Result<(String, String), ExitCode> {
    if input_arg == "-" {
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("error: failed to read stdin: {}", e);
            return Err(ExitCode::from(2));
        }
        Ok(("<stdin>".to_string(), buf))
    } else {
        match std::fs::read_to_string(input_arg) {
            Ok(s) => Ok((input_arg.to_string(), s)),
            Err(e) => {
                eprintln!("error: {}: {}", input_arg, e);
                Err(ExitCode::from(2))
            }
        }
    }
}
fn run_desugar(input_arg: &str) -> ExitCode {
    let (filename, source) = match read_input(input_arg) {
        Ok(fs) => fs,
        Err(code) => return code,
    };
    match lini::desugar_source(&source) {
        Ok(s) => {
            print!("{}", s);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}", e.display_with_source(&source, &filename));
            ExitCode::from(1)
        }
    }
}

/// `lini highlight` — the build-time door onto [`lini::highlight_html`], for a
/// host that renders a listing without linking the crate (the website's
/// no-dependency build; any static-site generator). `--css` prints the palette
/// those spans wear, so the markup and its colours come from one place.
///
/// It never parses, so a file mid-edit still highlights and the only failure
/// left is I/O — the same bargain an editor's tokenizer strikes [SPEC 20].
fn run_highlight(input_arg: Option<&str>, css: bool) -> ExitCode {
    if css {
        print!("{}", lini::highlight_css());
        return ExitCode::SUCCESS;
    }
    let Some(input_arg) = input_arg else {
        eprintln!("error: an input file is required — or '--css' for the palette");
        return ExitCode::from(3);
    };
    let (_, source) = match read_input(input_arg) {
        Ok(fs) => fs,
        Err(code) => return code,
    };
    print!("{}", lini::highlight_html(&source));
    ExitCode::SUCCESS
}

fn recompile(input: &Path, opts: &lini::Options, build: &Build) {
    let start = Instant::now();
    let source = match std::fs::read_to_string(input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: read {}: {}", input.display(), e);
            return;
        }
    };
    if build.run(&source, &input.display().to_string(), opts) == 0 {
        let ms = start.elapsed().as_millis();
        match build.form {
            Form::Check => eprintln!("ok ({} ms) — check passed", ms),
            _ => eprintln!(
                "ok ({} ms) → {}",
                ms,
                build.output.as_deref().unwrap_or(Path::new("-")).display()
            ),
        }
    }
}

/// Resolve a `--theme` argument to its `--lini-*` CSS: a built-in name, then a
/// `light/dark` pair of built-ins, else — when `files` allows — a file path.
fn theme_css_for(arg: &str, files: bool) -> Result<String, ExitCode> {
    if let Some(css) = lini::builtin_css(arg) {
        return Ok(css);
    }
    if let Some((l, r)) = arg.split_once('/')
        && let Some(css) = lini::pair_css(l.trim(), r.trim())
    {
        return Ok(css);
    }
    if !files {
        eprintln!(
            "error: theme '{}' is not a built-in (try: {}), and --no-fs reads no theme file",
            arg,
            theme_names()
        );
        return Err(ExitCode::from(3));
    }
    match std::fs::read_to_string(arg) {
        Ok(s) => Ok(s),
        Err(e) => {
            eprintln!(
                "error: theme '{}': not a built-in (try: {}), and reading it as a file failed: {}",
                arg,
                theme_names(),
                e
            );
            Err(ExitCode::from(2))
        }
    }
}

fn theme_names() -> String {
    lini::list_themes()
        .iter()
        .map(|(n, _)| *n)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `lini theme [NAME]` — list the built-in themes, or print one as `--lini-*`
/// CSS for a user to copy [SPEC 18].
fn run_theme(name: Option<&str>) -> ExitCode {
    match name {
        None => {
            for (n, desc) in lini::list_themes() {
                println!("{:15} {}", n, desc);
            }
            ExitCode::SUCCESS
        }
        Some(n) => match lini::builtin_css(n) {
            Some(css) => {
                print!("{}", css);
                ExitCode::SUCCESS
            }
            None => {
                eprintln!(
                    "error: unknown theme '{}' (try one of: {})",
                    n,
                    theme_names()
                );
                ExitCode::from(3)
            }
        },
    }
}
