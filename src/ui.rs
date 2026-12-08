//! How DownVid's output looks in the terminal: one palette for everything it
//! prints, so the same kind of information always looks the same.
//!
//! | look   | used for                                                        |
//! |--------|-----------------------------------------------------------------|
//! | bold   | the main value of a line: a title, a version, the saved file    |
//! | cyan   | DownVid's markers and numbers: ▶, ♪, list numbers, bars, labels |
//! | dim    | secondary details: separators, years, plays, hints, paths       |
//! | green  | done: ✓ Saved                                                   |
//! | yellow | warnings and things to notice (explicit, not installed yet)     |
//! | red    | errors                                                          |
//!
//! Without colors the text is the same, so nothing depends on them. Each
//! stream decides on its own: colors are off when it is not a terminal (the
//! saved path piped to a script stays plain), with `NO_COLOR` set or
//! `TERM=dumb`, and on with `CLICOLOR_FORCE`; `--color always|never`
//! overrides all of these.

use std::ffi::OsString;
use std::fmt::Display;
use std::time::Duration;

use clap::ValueEnum;
use clap::builder::styling::{AnsiColor, Effects, Styles};
use console::{Style, StyledObject};
use indicatif::{ProgressBar, ProgressStyle};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorWhen {
    /// Colors when writing to a terminal (and NO_COLOR is not set).
    #[default]
    Auto,
    /// Always colors, also when piped (e.g. into `less -R`).
    Always,
    /// Never colors.
    Never,
}

impl From<ColorWhen> for clap::ColorChoice {
    fn from(c: ColorWhen) -> Self {
        match c {
            ColorWhen::Auto => clap::ColorChoice::Auto,
            ColorWhen::Always => clap::ColorChoice::Always,
            ColorWhen::Never => clap::ColorChoice::Never,
        }
    }
}

/// `--color` read before clap parses the command line, so that clap's own
/// help and errors follow it too. A bad value is left to clap to report.
pub fn color_from_args(args: impl IntoIterator<Item = OsString>) -> ColorWhen {
    let mut when = ColorWhen::Auto;
    let mut args = args.into_iter().skip(1);
    while let Some(a) = args.next() {
        let value = match a.to_str() {
            Some("--") => break,
            Some("--color") => args.next(),
            Some(s) => match s.strip_prefix("--color=") {
                Some(v) => Some(v.into()),
                None => continue,
            },
            None => continue,
        };
        if let Some(w) =
            value.and_then(|v| v.to_str().and_then(|v| ColorWhen::from_str(v, true).ok()))
        {
            when = w;
        }
    }
    when
}

/// Settles colors for standard output and standard error.
pub fn init(when: ColorWhen) {
    // Asked even when overridden: on Windows this also switches the console
    // to ANSI colors.
    let (out, err) = (console::colors_enabled(), console::colors_enabled_stderr());
    let (out, err) = match when {
        ColorWhen::Auto => (out, err),
        ColorWhen::Always => (true, true),
        ColorWhen::Never => (false, false),
    };
    console::set_colors_enabled(out);
    console::set_colors_enabled_stderr(err);
}

/// `--help` in the same colors: green headings, cyan options and values.
pub fn help_styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Green.on_default() | Effects::BOLD)
        .usage(AnsiColor::Green.on_default() | Effects::BOLD)
        .literal(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Cyan.on_default())
        .error(AnsiColor::Red.on_default() | Effects::BOLD)
        .valid(AnsiColor::Green.on_default() | Effects::BOLD)
        .invalid(AnsiColor::Yellow.on_default() | Effects::BOLD)
}

/// An "Examples:" section for `--help`, styled like clap's own headings;
/// clap removes the colors where it shows none.
pub fn help_examples(lines: &[&str]) -> String {
    let styles = help_styles();
    let (h, l) = (styles.get_header(), styles.get_literal());
    let mut s = format!("{h}Examples:{h:#}");
    for line in lines {
        let rest = line.strip_prefix("downvid").unwrap_or(line);
        s.push_str(&format!("\n  {l}downvid{l:#}{rest}"));
    }
    s
}

/// Paints text for one stream, following that stream's color setting.
#[derive(Clone, Copy)]
pub struct Paint {
    stderr: bool,
}

/// Standard output: lists, `downvid tools`, the saved path for scripts.
pub const OUT: Paint = Paint { stderr: false };
/// Standard error: headers, progress, messages.
pub const ERR: Paint = Paint { stderr: true };

impl Paint {
    fn paint<D>(self, style: Style, d: D) -> StyledObject<D> {
        let style = if self.stderr {
            style.for_stderr()
        } else {
            style.for_stdout()
        };
        style.apply_to(d)
    }

    /// The main value of a line: a title, a version, the saved file.
    pub fn bold<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().bold(), d)
    }

    /// DownVid's markers and numbers: ▶, ♪, `[2/5]`, list numbers.
    pub fn accent<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().cyan().bold(), d)
    }

    /// Labels in front of values (`downvid tools`), the music source.
    pub fn label<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().cyan(), d)
    }

    /// Secondary details: separators, hints, paths in parentheses.
    pub fn dim<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().dim(), d)
    }

    pub fn ok<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().green().bold(), d)
    }

    pub fn warn<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().yellow().bold(), d)
    }

    pub fn error<D>(self, d: D) -> StyledObject<D> {
        self.paint(Style::new().red().bold(), d)
    }

    /// The details of a line joined by a dim " · ".
    pub fn join<I, D>(self, parts: I) -> String
    where
        I: IntoIterator<Item = D>,
        D: Display,
    {
        let sep = self.dim(" · ").to_string();
        parts
            .into_iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(&sep)
    }
}

/// `error: …` on standard error.
pub fn error(msg: impl Display) {
    eprintln!("{} {msg}", ERR.error("error:"));
}

/// `warning: …` on standard error.
pub fn warning(msg: impl Display) {
    eprintln!("{} {msg}", ERR.warn("warning:"));
}

const TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ ";
const BAR_CHARS: &str = "━━─";

fn spinner_with(template: &str, msg: String, quiet: bool) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::with_template(template)
            .unwrap()
            .tick_chars(TICKS),
    );
    pb.enable_steady_tick(Duration::from_millis(100));
    pb.set_message(msg);
    pb
}

/// A spinner while DownVid waits (reading a link, searching).
pub fn spinner(msg: String, quiet: bool) -> ProgressBar {
    spinner_with("{spinner:.cyan.bold} {msg}", msg, quiet)
}

/// A spinner for a step of a download, under its ▶ header.
pub fn step_spinner(msg: String, quiet: bool) -> ProgressBar {
    spinner_with("  {spinner:.cyan.bold} {msg}", msg, quiet)
}

/// A progress bar; `template` uses `{bar}` for the bar itself, which is
/// drawn cyan on a dim track.
pub fn bar(quiet: bool, template: &str) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::new(0);
    let template = template.replace("{bar}", "{bar:30.cyan/dim}");
    pb.set_style(
        ProgressStyle::with_template(&template)
            .unwrap()
            .progress_chars(BAR_CHARS),
    );
    pb.enable_steady_tick(Duration::from_millis(200));
    pb
}

/// Bytes downloaded: percent, done/total, speed and time left.
pub fn bytes_bar(quiet: bool) -> ProgressBar {
    bar(
        quiet,
        &format!(
            "  {{bar}} {{percent:>3.bold}}% {{binary_bytes:>9}}/{{binary_total_bytes:<9}} \
             {{binary_bytes_per_sec:>11.green}} {} {{eta}}",
            ERR.dim("ETA")
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> ColorWhen {
        color_from_args(a.iter().map(OsString::from))
    }

    #[test]
    fn color_flag() {
        assert_eq!(args(&["downvid", "url"]), ColorWhen::Auto);
        assert_eq!(
            args(&["downvid", "--color", "never", "url"]),
            ColorWhen::Never
        );
        assert_eq!(args(&["downvid", "--color=always"]), ColorWhen::Always);
        assert_eq!(
            args(&["downvid", "music", "-s", "x", "--color", "NEVER"]),
            ColorWhen::Never
        );
        // Left to clap to report.
        assert_eq!(args(&["downvid", "--color", "pink"]), ColorWhen::Auto);
        // After "--" it is a link, not an option.
        assert_eq!(args(&["downvid", "--", "--color=never"]), ColorWhen::Auto);
    }

    #[test]
    fn plain_without_colors() {
        console::set_colors_enabled(false);
        assert_eq!(OUT.join(["a", "b", "c"]), "a · b · c");
        assert_eq!(OUT.accent("12.").to_string(), "12.");
        // Always styled: clap removes the colors where it shows none.
        let ex = help_examples(&["downvid -l URL"]);
        assert_eq!(
            console::strip_ansi_codes(&ex),
            "Examples:\n  downvid -l URL"
        );
    }
}
