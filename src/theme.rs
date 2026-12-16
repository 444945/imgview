//! Colours. Read at startup from `$XDG_CONFIG_HOME/imgview/theme.toml`
//! (normally `~/.config/imgview/theme.toml`), and again on SIGUSR1:
//!
//! ```toml
//! background     = "#1a1a1a"   # behind the image, and under transparent pixels
//! bar_background = "#111111"   # info bar
//! bar_border     = "#2a2a2a"   # 1px line above the info bar
//! text           = "#e6e6e6"   # image count and metadata
//! text_dim       = "#8a8a8a"   # controls hint
//! ```
//!
//! Every key is optional; missing ones keep the built-in default. Only this
//! flat `key = "#rrggbb"` form is read (single quotes and `#rrggbbaa` too,
//! alpha ignored), so the file stays valid TOML without a TOML parser. Theme
//! generators write this file, then `pkill -USR1 -x imgview`.

use std::{
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub background: u32,
    pub bar_background: u32,
    pub bar_border: u32,
    pub text: u32,
    pub text_dim: u32,
}

pub const DEFAULT: Theme = Theme {
    background: 0x1a1a1a,
    bar_background: 0x111111,
    bar_border: 0x2a2a2a,
    text: 0xe6e6e6,
    text_dim: 0x8a8a8a,
};

impl Default for Theme {
    fn default() -> Self {
        DEFAULT
    }
}

impl Theme {
    fn field(&mut self, key: &str) -> Option<&mut u32> {
        Some(match key {
            "background" => &mut self.background,
            "bar_background" => &mut self.bar_background,
            "bar_border" => &mut self.bar_border,
            "text" => &mut self.text,
            "text_dim" => &mut self.text_dim,
            _ => return None,
        })
    }

    /// Parses theme.toml on top of the defaults. Bad lines are reported in
    /// the second value and otherwise ignored.
    pub fn parse(src: &str) -> (Self, Vec<String>) {
        let mut theme = DEFAULT;
        let mut errors = Vec::new();
        for (n, line) in src.lines().enumerate() {
            let line = line.trim();
            // Sections are allowed (and ignored) so a generator can add a header.
            if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let mut err = |msg: String| errors.push(format!("line {}: {msg}", n + 1));
            let Some((key, value)) = line.split_once('=') else {
                err(format!("expected `key = \"#rrggbb\"`, got `{line}`"));
                continue;
            };
            let key = key.trim().trim_matches('"');
            let Some(slot) = theme.field(key) else {
                err(format!("unknown key `{key}`"));
                continue;
            };
            // The value is quoted (its '#' would otherwise start a comment);
            // anything after the closing quote is a comment.
            let value = value.trim();
            let hex = value
                .chars()
                .next()
                .filter(|q| matches!(q, '"' | '\''))
                .and_then(|q| value[1..].split_once(q))
                .map(|(inner, _)| inner)
                .and_then(parse_hex);
            match hex {
                Some(c) => *slot = c,
                None => err(format!("`{key}`: expected a colour like \"#1a1a1a\", got {value}")),
            }
        }
        (theme, errors)
    }
}

/// `#rrggbb` or `#rrggbbaa` (the `#` is optional) as 0RGB. Alpha is
/// ignored: there is nothing behind the window to blend with.
fn parse_hex(s: &str) -> Option<u32> {
    let s = s.strip_prefix('#').unwrap_or(s);
    if !matches!(s.len(), 6 | 8) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(&s[..6], 16).ok()
}

pub fn path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(dir.join("imgview").join("theme.toml"))
}

/// Reads the theme file. A missing file means the defaults, silently.
pub fn load() -> Theme {
    let Some(path) = path() else { return DEFAULT };
    let src = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DEFAULT,
        Err(e) => {
            eprintln!("imgview: {}: {e}", path.display());
            return DEFAULT;
        }
    };
    let (theme, errors) = Theme::parse(&src);
    for e in errors {
        eprintln!("imgview: {}: {e}", path.display());
    }
    theme
}

// The active theme, readable from any thread (decoders composite transparent
// pixels over the background).
static BACKGROUND: AtomicU32 = AtomicU32::new(DEFAULT.background);
static BAR_BACKGROUND: AtomicU32 = AtomicU32::new(DEFAULT.bar_background);
static BAR_BORDER: AtomicU32 = AtomicU32::new(DEFAULT.bar_border);
static TEXT: AtomicU32 = AtomicU32::new(DEFAULT.text);
static TEXT_DIM: AtomicU32 = AtomicU32::new(DEFAULT.text_dim);

pub fn current() -> Theme {
    Theme {
        background: BACKGROUND.load(Relaxed),
        bar_background: BAR_BACKGROUND.load(Relaxed),
        bar_border: BAR_BORDER.load(Relaxed),
        text: TEXT.load(Relaxed),
        text_dim: TEXT_DIM.load(Relaxed),
    }
}

pub fn set(t: Theme) {
    BACKGROUND.store(t.background, Relaxed);
    BAR_BACKGROUND.store(t.bar_background, Relaxed);
    BAR_BORDER.store(t.bar_border, Relaxed);
    TEXT.store(t.text, Relaxed);
    TEXT_DIM.store(t.text_dim, Relaxed);
}

pub fn background() -> u32 {
    BACKGROUND.load(Relaxed)
}

#[cfg(unix)]
fn sigusr1() -> libc::sigset_t {
    // SAFETY: initialises a locally owned sigset_t.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR1);
        set
    }
}

/// Blocks SIGUSR1 so its default action (terminate) never fires; call it
/// first thing in `main`, before any thread starts, since threads inherit the
/// mask. `on_sigusr1` then receives it with `sigwait`.
#[cfg(unix)]
pub fn block_sigusr1() {
    // SAFETY: plain libc call on an initialised sigset_t.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &sigusr1(), std::ptr::null_mut()) };
}

/// Calls `on_signal` on a dedicated thread for every SIGUSR1, until it
/// returns false. Needs `block_sigusr1` first.
#[cfg(unix)]
pub fn on_sigusr1(on_signal: impl Fn() -> bool + Send + 'static) {
    std::thread::spawn(move || {
        let set = sigusr1();
        loop {
            let mut sig = 0;
            // SAFETY: valid sigset_t and out-pointer.
            if unsafe { libc::sigwait(&set, &mut sig) } == 0 && !on_signal() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_theme() {
        let (t, errors) = Theme::parse(
            "# generated\n[colors]\nbackground = \"#0A0b0c\"  # canvas\ntext=\"ffffff\"\n",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(t.background, 0x0a0b0c);
        assert_eq!(t.text, 0xffffff);
        assert_eq!(t.bar_border, DEFAULT.bar_border);
    }

    #[test]
    fn accepts_single_quotes_and_alpha() {
        let (t, errors) = Theme::parse("background = '#102030'\ntext = \"#405060ff\"\n");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(t.background, 0x102030);
        assert_eq!(t.text, 0x405060);
    }

    #[test]
    fn reports_bad_lines_and_keeps_defaults() {
        let (t, errors) =
            Theme::parse("background = \"#12345\"\nnope = \"#000000\"\ntext = #ffffff\ngarbage\n");
        assert_eq!(t, DEFAULT);
        assert_eq!(errors.len(), 4, "{errors:?}");
    }
}
