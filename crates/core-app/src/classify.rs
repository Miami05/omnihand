//! Pure rules that decide whether a copy is probably a password: app lists, the
//! Edge settings-page title, known secret-key formats and a look-check for
//! random-looking text copied in a browser.
//!
//! Nothing here reads the clipboard, logs, or stores text. Thresholds are tuned
//! against the tables in the tests; a false alarm costs the user one click.

/// Password-manager apps: lower-case Windows exe names and macOS bundle ids.
const PASSWORD_APPS: &[&str] = &[
    "keepass.exe",
    "keepassxc.exe",
    "bitwarden.exe",
    "1password.exe",
    "enpass.exe",
    "proton pass.exe",
    "com.apple.Passwords",
    "com.apple.keychainaccess",
    "com.1password.1password",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
    "com.agilebits.onepassword7",
    "in.sinew.Enpass-Desktop",
    "me.proton.pass.electron",
    "com.markmcguill.strongbox",
    "com.markmcguill.strongbox.pro",
    "com.markmcguill.strongbox.mac",
    "com.markmcguill.strongbox.mac.pro",
];

/// Web browsers: lower-case Windows exe names and macOS bundle ids.
const BROWSERS: &[&str] = &[
    "msedge.exe",
    "chrome.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "firefox.exe",
    "helium.exe",
    "arc.exe",
    "com.microsoft.edgemac",
    "com.google.Chrome",
    "com.brave.Browser",
    "com.operasoftware.Opera",
    "com.vivaldi.Vivaldi",
    "org.mozilla.firefox",
    "com.apple.Safari",
    "company.thebrowser.Browser",
    "net.imput.helium",
];

/// Window-title prefix of every Edge settings page (German UI).
pub(crate) const EDGE_TITLE_DE: &str = "Einstellungen - ";
/// Window-title prefix of every Edge settings page (English UI).
pub(crate) const EDGE_TITLE_EN: &str = "Settings - ";

fn in_list(list: &[&str], id: &str) -> bool {
    list.iter().any(|p| p.eq_ignore_ascii_case(id))
}

/// True if `id` (Windows exe name or macOS bundle id) is a password manager.
pub fn is_password_app(id: &str) -> bool {
    in_list(PASSWORD_APPS, id)
}

/// True if `id` (Windows exe name or macOS bundle id) is a web browser.
pub fn is_browser(id: &str) -> bool {
    in_list(BROWSERS, id)
}

/// True for Edge showing one of its settings pages, where the password list lives.
/// The window title is the same generic one for every settings page, so all of
/// them count (copies from Edge settings are rare).
pub fn is_edge_password_page(id: &str, title: &str) -> bool {
    id.eq_ignore_ascii_case("msedge.exe")
        && (title.starts_with(EDGE_TITLE_DE) || title.starts_with(EDGE_TITLE_EN))
}

// ---------------------------------------------------------------------------
// Known secret keys
// ---------------------------------------------------------------------------

fn all(s: &str, ok: impl Fn(char) -> bool) -> bool {
    s.chars().all(ok)
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_word_dash(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `s` starts with `prefix` and at least `min` chars of `ok` follow it.
fn prefixed(s: &str, prefix: &str, min: usize, ok: impl Fn(char) -> bool) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|rest| rest.chars().count() >= min && all(rest, ok))
}

fn is_jwt(tok: &str) -> bool {
    let parts: Vec<&str> = tok.split('.').collect();
    parts.len() == 3
        && parts[0].starts_with("eyJ")
        && parts.iter().all(|p| !p.is_empty() && all(p, is_word_dash))
}

fn known_token(tok: &str) -> bool {
    ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]
        .iter()
        .any(|p| prefixed(tok, p, 30, is_word))
        || prefixed(tok, "github_pat_", 40, is_word)
        || prefixed(tok, "glpat-", 20, is_word_dash)
        || prefixed(tok, "sk-", 32, is_word_dash)
        || ["AKIA", "ASIA"].iter().any(|p| {
            tok.len() == 20
                && prefixed(tok, p, 16, |c| c.is_ascii_uppercase() || c.is_ascii_digit())
        })
        || ["xoxa-", "xoxb-", "xoxp-", "xoxr-", "xoxs-"]
            .iter()
            .any(|p| prefixed(tok, p, 10, is_word_dash))
        || is_jwt(tok)
}

fn is_token_separator(c: char) -> bool {
    c.is_whitespace() || "=:\"',;()<>[]{}`|*&?/#@\\".contains(c)
}

/// True if the text holds a well-known secret-key format (GitHub, GitLab, OpenAI
/// style, AWS access key id, Slack, JWT) or a PEM private key. Applies to every app.
pub fn known_key(text: &str) -> bool {
    let t = text.trim();
    if t.lines().any(|l| {
        let l = l.trim();
        l.starts_with("-----BEGIN ") && l.contains("PRIVATE KEY")
    }) {
        return true;
    }
    t.split(is_token_separator)
        // A key at the end of a sentence: `ghp_...` followed by `.`, `!` or `?`.
        .map(|s| s.trim_end_matches(['.', '!', '?']))
        .filter(|s| !s.is_empty())
        .any(known_token)
}

// ---------------------------------------------------------------------------
// Look-check
// ---------------------------------------------------------------------------

fn is_uuid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_semver(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut parts = s.splitn(3, '.');
    let numeric =
        |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    let lead_digit =
        |p: Option<&str>| p.is_some_and(|p| p.starts_with(|c: char| c.is_ascii_digit()));
    numeric(parts.next()) && numeric(parts.next()) && lead_digit(parts.next())
}

fn is_iban(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 15
        && b.len() <= 34
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..4].iter().all(u8::is_ascii_digit)
        && b[4..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn is_ups_tracking(s: &str) -> bool {
    s.len() == 18 && s.starts_with("1Z") && s[2..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// Every segment of a path is plain (letters, digits, `._-~+`) and word-shaped,
/// however short, so a prefix cannot excuse a random suffix (`~/k7#Qp!2xLm9vR`,
/// `qz.vn/Qp2x/Lm9vR`).
fn plain_segments(rest: &str) -> bool {
    rest.split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .all(|seg| all(seg, |c| c.is_alphanumeric() || "._-~+".contains(c)) && is_word_shaped(seg))
}

/// Environment variables a copied path really starts with.
const ENV_NAMES: &[&str] = &[
    "HOME",
    "USER",
    "PWD",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    "TEMP",
    "TMP",
    "PROGRAMFILES",
    "PROGRAMDATA",
    "SYSTEMROOT",
    "WINDIR",
    "HOMEPATH",
    "HOMEDRIVE",
    "ONEDRIVE",
    "PUBLIC",
];

fn is_env_name(name: &str) -> bool {
    ENV_NAMES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

fn is_path(s: &str) -> bool {
    let b = s.as_bytes();
    (s.starts_with('/') && plain_segments(s))
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

/// A lower-case host name such as `github.com` (at least one dot, a letter TLD).
fn is_host(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && all(l, |c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
                })
        })
        && labels.last().is_some_and(|tld| {
            (2..=24).contains(&tld.len()) && all(tld, |c| c.is_ascii_lowercase())
        })
}

/// A host with an optional port or path, no scheme: `github.com/Miami05/omnihand`.
fn is_host_path(s: &str) -> bool {
    let (host_port, rest) = s.split_once('/').unwrap_or((s, ""));
    let (host, port) = host_port.split_once(':').unwrap_or((host_port, ""));
    is_host(host) && all(port, |c| c.is_ascii_digit()) && plain_segments(rest)
}

fn is_email(s: &str) -> bool {
    s.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && all(local, |c| c.is_ascii_alphanumeric() || "._%+-".contains(c))
            && is_host(&domain.to_ascii_lowercase())
            // Each label is written in one plain way: `example`, `Example`,
            // `COM`, or as words (`GitHub`, `MyCompany`); never mixed like
            // `iR` or `POttB`.
            && domain.split('.').all(|l| {
                let rest = l.get(1..).unwrap_or("");
                all(l, |c| !c.is_ascii_uppercase())
                    || all(l, |c| !c.is_ascii_lowercase())
                    || all(rest, |c| !c.is_ascii_uppercase())
                    || is_word_part(l)
            })
    })
}

/// A generated passphrase: 3 or more words of 3-10 letters joined by one
/// separator, with small letters and a capital or a number (`Cabin-Lemon-Tulip7`, Bitwarden
/// and 1Password style). Checked before the word allow-list, which would
/// otherwise take it for ordinary words.
fn is_passphrase(t: &str) -> bool {
    let Some(sep) = t.chars().find(|c| "-_.~,+".contains(*c)) else {
        return false;
    };
    let words: Vec<&str> = t.split(sep).collect();
    let has_upper = t.chars().any(char::is_uppercase);
    let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
    words.len() >= 3
        && words.iter().all(|w| {
            let letters = w.trim_matches(|c: char| c.is_ascii_digit());
            (3..=10).contains(&letters.chars().count())
                && all(letters, char::is_alphabetic)
                && all(w, |c| c.is_alphanumeric())
        })
        // Small letters, plus a capital or a number: `plethora-knapsack-endnote4`
        // and `Plethora-Knapsack-Endnote` are generated too. Upper-case codes
        // (`SKU-RED-XLARGE123`) have no small letters. A `.` phrase needs a
        // capital, so host names (`docs2.example.com`) stay normal.
        && t.chars().any(char::is_lowercase)
        && (has_upper || (sep != '.' && digits > 0))
        // Generators add one number; order and invoice numbers have more.
        && digits <= 2
}

/// A path that starts with a home or environment variable: `~/x`, `$HOME/.config`,
/// `%APPDATA%/omnihand`. File names (`Rechnung_2026-12.pdf`) are word-shaped,
/// so they need no rule of their own: an extension never excuses a random name.
fn is_env_path(s: &str) -> bool {
    let path_rest = |r: &str| (r.is_empty() || r.starts_with(['/', '\\'])) && plain_segments(r);
    if s.starts_with("~/") || s.starts_with("~\\") {
        return plain_segments(&s[2..]);
    }
    if let Some(rest) = s.strip_prefix('$') {
        let n = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .count();
        return is_env_name(&rest[..n]) && path_rest(&rest[n..]);
    }
    if let Some(rest) = s.strip_prefix('%') {
        return rest
            .split_once('%')
            .is_some_and(|(name, after)| is_env_name(name) && path_rest(after));
    }
    false
}

/// Characters that split ordinary words, numbers and codes. `#` only counts as
/// a leading tag (`#Rust2024Edition`), never between parts.
const WORD_SEPARATORS: &str = "-_.,:/\\<>()[]{}+";

/// One part made of words, capitals and numbers: `iPhone16Pro`, `5800X3D`,
/// `MyDocument`, `x86`. Rules that random strings rarely meet:
/// - a run of capitals is an acronym (`PDF`, `X`) unless one capital starts a word;
///   capitals straight into lower case (`QZXrtu`) are not a word;
/// - a single lower-case letter only starts the part (`iPhone`, `x86`, `My`);
/// - when the part mixes cases:
///   - every word has a vowel and one word has at least 3 letters (`Qzx`, `Vmn`,
///     `aB`, `Gh` are not words);
///   - a lower-case word after a number has 3 or more letters (`16Pro` is fine,
///     `2xa` is not);
///   - at most one acronym or lone capital (`getHTTPResponse2`, `X509Certificate`;
///     not `2Wrux1N7CHUW`);
///   - at most one of the rare letters `j`, `q`, `z` (`jodF0Lku`, `Tjqio` are noise).
fn is_word_part(part: &str) -> bool {
    let c: Vec<char> = part.chars().collect();
    let mixed = c.iter().any(|x| x.is_uppercase()) && c.iter().any(|x| x.is_lowercase());
    let mut long_word = false;
    let mut capital_groups = 0;
    let mut rare = 0;
    let mut i = 0;
    while i < c.len() {
        let start = i;
        if c[i].is_ascii_digit() {
            while i < c.len() && c[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        if !c[i].is_alphabetic() {
            return false;
        }
        // Letters without case (Japanese, Chinese, Arabic ...): a word as is.
        // Always moves on, so the loop cannot stall.
        if !c[i].is_uppercase() && !c[i].is_lowercase() {
            while i < c.len()
                && c[i].is_alphabetic()
                && !c[i].is_uppercase()
                && !c[i].is_lowercase()
            {
                i += 1;
            }
            continue;
        }
        let mut uppers = 0;
        while i < c.len() && c[i].is_uppercase() {
            i += 1;
            uppers += 1;
        }
        let lower = i;
        while i < c.len() && c[i].is_lowercase() {
            i += 1;
        }
        let lowers = i - lower;
        // An acronym (`HTTP` in `HTTPResponse`) or a lone capital (`X` in `X509`).
        if mixed && (uppers >= 2 || (uppers == 1 && lowers == 0)) {
            capital_groups += 1;
            if capital_groups > 1 {
                return false;
            }
        }
        if lowers == 0 {
            continue; // capitals only: an acronym or code letters
        }
        if mixed && uppers == 0 && start != 0 && lowers < 3 {
            return false;
        }
        // An acronym before a word: `HTTPResponse` is HTTP + Response, so the
        // word starts at the last capital (`QZXrtu` is QZ + Xrtu).
        let word_start = if uppers > 1 { lower - 1 } else { start };
        if (lowers == 1 && word_start != 0) || (uppers > 1 && lowers < 3) {
            return false;
        }
        if mixed {
            let word: String = c[word_start..i].iter().collect::<String>().to_lowercase();
            rare += word.chars().filter(|x| "jqz".contains(*x)).count();
            if rare > 1 {
                return false;
            }
            let vowel = |x: char| "aeiouyäöü".contains(x);
            // Long German compounds have 4 consonants in a row
            // (`Rechnungsnummer`); short random words do not get that much room.
            let max_run = if word.chars().count() >= 10 { 4 } else { 3 };
            // The vowel test knows only Latin letters; generators use only
            // ASCII, so words without any (`Привет`) are taken as they are.
            let latin = word.chars().any(|x| x.is_ascii_alphabetic());
            if latin && (!word.chars().any(vowel) || longest_run(&word, |x| !vowel(x)) > max_run) {
                return false;
            }
            long_word |= word.chars().count() >= 3;
        }
    }
    !mixed || long_word
}

/// The longest run of characters that meet `f`.
fn longest_run(s: &str, f: impl Fn(char) -> bool) -> usize {
    let (mut best, mut run) = (0, 0);
    for c in s.chars() {
        run = if f(c) { run + 1 } else { 0 };
        best = best.max(run);
    }
    best
}

/// Ordinary words, numbers and codes joined by separators: `Ryzen7-5800X3D`,
/// `Vec<String>`, `Zoom-ID:8745`, `Hello,World!`.
fn is_word_shaped(s: &str) -> bool {
    // A closing ! . ? ends a sentence only when the text has no digit, so
    // `Test-Pass-123!` keeps its symbol.
    let s = match s.strip_suffix(['!', '.', '?']) {
        Some(rest) if !rest.chars().any(|c| c.is_ascii_digit()) => rest,
        _ => s,
    };
    let s = s.strip_prefix('#').unwrap_or(s);
    let parts: Vec<&str> = s
        .split(|c: char| WORD_SEPARATORS.contains(c))
        .filter(|p| !p.is_empty())
        .collect();
    // Real codes switch between letters and digits a few times
    // (`Photo1Edit2Final3`: 5); random strings keep switching.
    let switches: Vec<usize> = parts.iter().map(|p| letter_digit_switches(p)).collect();
    !parts.is_empty()
        && parts.iter().all(|p| is_word_part(p))
        && switches.iter().all(|&n| n <= 5)
        && switches.iter().sum::<usize>() <= 6
}

/// How often the text switches between a letter and a digit.
fn letter_digit_switches(s: &str) -> usize {
    let c: Vec<char> = s.chars().collect();
    c.windows(2)
        .filter(|w| w[0].is_ascii_digit() != w[1].is_ascii_digit())
        .count()
}

/// Apple's strong password shape: three groups of six letters and digits
/// joined by `-`, with capital and small letters and a digit (`xavgyz-7boqwe-Zymcuv`).
fn is_apple_generated(t: &str) -> bool {
    let groups: Vec<&str> = t.split('-').collect();
    groups.len() == 3
        && groups
            .iter()
            .all(|g| g.len() == 6 && all(g, |c| c.is_ascii_alphanumeric()))
        && t.chars().any(|c| c.is_ascii_uppercase())
        && t.chars().any(|c| c.is_ascii_lowercase())
        && t.chars().any(|c| c.is_ascii_digit())
}

/// Clearly-not-a-password shapes: URLs, emails, ids, paths, versions, numbers,
/// host names, file names, env paths and word-like codes.
fn on_allow_list(t: &str) -> bool {
    t.chars().any(char::is_whitespace)
        || t.contains("://")
        || is_email(t)
        || is_host_path(t)
        || is_env_path(t)
        || is_word_shaped(t)
        || all(t, |c| c.is_ascii_digit() || "-./: ".contains(c))
        || is_uuid(t)
        || ((7..=64).contains(&t.len()) && all(t, |c| c.is_ascii_hexdigit()))
        || is_path(t)
        || is_semver(t)
        || is_iban(t)
        || is_ups_tracking(t)
}

fn entropy_bits_per_char(t: &str) -> f64 {
    use std::collections::HashMap;
    let mut counts: HashMap<char, usize> = HashMap::new();
    let mut n = 0usize;
    for c in t.chars() {
        *counts.entry(c).or_default() += 1;
        n += 1;
    }
    let n = n as f64;
    counts
        .values()
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// True if a single-token text looks like a generated password. No app logic:
/// callers apply this only to copies made in a browser.
pub fn looks_like_password(t: &str) -> bool {
    // Whitespace or a line break anywhere (also around the text) means it is not a
    // single generated token: spec 5.5 allow list.
    if t.chars().any(char::is_whitespace) {
        return false;
    }
    if is_apple_generated(t) || is_passphrase(t) {
        return true;
    }
    if t.is_empty() || on_allow_list(t) {
        return false;
    }
    let len = t.chars().count();
    if !(8..=64).contains(&len) {
        return false;
    }
    let lower = t.chars().any(char::is_lowercase);
    let upper = t.chars().any(char::is_uppercase);
    let digit = t.chars().any(|c| c.is_ascii_digit());
    let symbol = t.chars().any(|c| !c.is_alphanumeric());
    if [lower, upper, digit, symbol].iter().filter(|&&b| b).count() < 3 {
        return false;
    }
    let h = entropy_bits_per_char(t);
    // 2.7 bits: a random 12-char password with a few repeated characters
    // (`KqKdsqT7pMds`) still counts; `aaaa1111BBBB` does not.
    if h < 2.7 || h * (len as f64) < 32.0 {
        return false;
    }
    // Structured-ID guards: voucher / order codes and camelCase identifiers.
    let only_dash_symbols = t
        .chars()
        .filter(|c| !c.is_alphanumeric())
        .all(|c| c == '-' || c == '_');
    if !lower && only_dash_symbols {
        return false;
    }
    // camelCase identifiers (`getForegroundWindow2`) are word-shaped (allow list);
    // a bare run of lower-case letters is no proof: random strings have them too.
    true
}

/// A copy to hold back for a second look: a known key anywhere, or a
/// random-looking text copied in a browser.
pub fn is_suspect(text: &str, from_browser: bool) -> bool {
    known_key(text) || (from_browser && looks_like_password(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_apps_on_both_platforms() {
        for id in [
            "keepass.exe",
            "KeePassXC.exe",
            "bitwarden.exe",
            "1password.exe",
            "com.apple.Passwords",
            "org.keepassxc.keepassxc",
            "com.bitwarden.desktop",
        ] {
            assert!(is_password_app(id), "{id}");
        }
        assert!(!is_password_app("notepad.exe"));
        assert!(!is_password_app("msedge.exe"));
    }

    #[test]
    fn browsers_are_known() {
        for id in [
            "msedge.exe",
            "chrome.exe",
            "firefox.exe",
            "brave.exe",
            "opera.exe",
            "vivaldi.exe",
            "com.apple.Safari",
            "com.google.Chrome",
            "org.mozilla.firefox",
        ] {
            assert!(is_browser(id), "{id}");
        }
        assert!(!is_browser("code.exe"));
    }

    #[test]
    fn edge_password_page_needs_edge_and_title() {
        assert!(is_edge_password_page(
            "msedge.exe",
            "Einstellungen - Gesch\u{e4}ftlich \u{2013} Microsoft\u{200B} Edge"
        ));
        assert!(is_edge_password_page(
            "msedge.exe",
            "Settings - Personal - Microsoft Edge"
        ));
        assert!(!is_edge_password_page(
            "msedge.exe",
            "Settings \u{b7} GitHub - Microsoft Edge"
        ));
        assert!(!is_edge_password_page(
            "chrome.exe",
            "Settings - Personal - Google Chrome"
        ));
        assert!(!is_edge_password_page(
            "msedge.exe",
            "How to reset your password - Bing"
        ));
    }

    #[test]
    fn known_keys_anywhere() {
        for k in [
            "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "github_pat_11AAAAAAA0aaaaaaaaaaaa_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "glpat-aaaaaaaaaaaaaaaaaaaa",
            "sk-proj-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "AKIAABCDEFGHIJKLMNOP",
            concat!("xoxb-", "1111111111-2222222222-aaaaaaaaaaaaaaaaaaaaaaaa"),
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlc2lnbmF0dXJl",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----",
        ] {
            assert!(known_key(k), "{k}");
            assert!(is_suspect(k, false), "{k}");
        }
        assert!(!known_key("sk-1")); // too short
    }

    #[test]
    fn known_keys_inside_a_config_line() {
        assert!(known_key(
            "GITHUB_TOKEN=ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        assert!(!known_key("the ghp_ prefix marks GitHub tokens"));
    }

    #[test]
    fn known_keys_inside_a_url() {
        let k = "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for text in [
            format!("https://example.invalid/callback?token={k}&next=home"),
            format!("https://example.invalid/callback?next=home&token={k}"),
            format!("https://example.invalid/hook/{k}/run"),
            format!("https://example.invalid/page#{k}"),
            format!("https://{k}@example.invalid/repo.git"),
        ] {
            assert!(known_key(&text), "{text}");
        }
        assert!(!known_key("https://example.invalid/callback?next=home&x=1"));
    }

    #[test]
    fn known_keys_wrapped_in_markup_or_punctuation() {
        let k = "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for text in [
            format!("`{k}`"),
            format!("[{k}]"),
            format!("{{{k}}}"),
            format!("Use {k}."),
            format!("token: {k}!"),
            format!("*{k}*"),
        ] {
            assert!(known_key(&text), "{text}");
        }
        assert!(!known_key("ghp_ is the prefix."));
    }

    #[test]
    fn strongbox_bundle_ids() {
        for id in [
            "com.markmcguill.strongbox",
            "com.markmcguill.strongbox.pro",
            "com.markmcguill.strongbox.mac.pro",
        ] {
            assert!(is_password_app(id), "{id}");
        }
    }

    #[test]
    fn text_with_surrounding_whitespace_is_normal() {
        for t in [
            " k7#Qp!2xLm9vR
",
            "Content-Type:

",
            "	Test-Pass-123!",
        ] {
            assert!(!is_suspect(t, true), "{t:?}");
        }
        assert!(is_suspect("k7#Qp!2xLm9vR", true));
    }

    #[test]
    fn generated_passwords_from_a_browser_are_suspect() {
        for p in [
            "k7#Qp!2xLm9vR",
            "Test-Pass-123!",
            "Vb8$wq2Lz!eR4n",
            "hT3xQ9mPz2Lk7wB4",
        ] {
            assert!(is_suspect(p, true), "{p}");
            assert!(!is_suspect(p, false), "{p}");
        }
    }

    #[test]
    fn normal_browser_copies_stay_normal() {
        for t in [
            "Hello world",
            "https://example.com/a?b=c&token=Ab3dEf9",
            "max.mustermann@example.de",
            "123456",
            "2026-12-08",
            "550e8400-e29b-41d4-a716-446655440000",
            "c49443f",
            "3f786850e387550fdab836ed7e6dc881de23001b",
            "C:\\Users\\me\\AppData",
            "/usr/local/bin",
            "v1.24.6-rc1",
            "DE89370400440532013000",
            "1Z999AA10123456784",
            "SUMMER2026-AX7",
            "getForegroundWindow2",
            "Passwortmanager",
            "mein hund heisst bello",
        ] {
            assert!(!is_suspect(t, true), "{t}");
        }
    }

    /// Shapes found by the final check that used to be held back.
    #[test]
    fn ordinary_names_codes_and_paths_stay_normal() {
        for t in [
            "github.com/Miami05/omnihand",
            "MyDocument_v2.docx",
            "Rechnung_2026-12.pdf",
            "iPhone16Pro",
            "Ryzen7-5800X3D",
            "#Rust2024Edition",
            "x86_64-pc-windows-msvc",
            "Hello,World!",
            "Vec<String>",
            "$HOME/.config",
            "%APPDATA%/omnihand",
            "Kundennr.4711-A",
            "Zoom-ID:8745",
            "SKU-4711-XL",
            "/tmp/Photo1Edit2Final3.jpg",
            "IMG_20261209_143012.jpg",
            // Third review pass.
            "Jane.Doe@Example.COM",
            "getHTTPResponse2",
            "parseXMLFile",
            "日本語",
            "東京タワー2026",
            "Привет-Мир",
            "report(1).pdf",
            "example.com:8080",
            "~/projects/clipmesh",
            // Upper-case product codes: no small letters, so never a passphrase.
            "SKU-RED-XLARGE123",
            "ART-BLUE-MEDIUM42",
            "ABC123-DEF456-GHI789",
            // Fourth review pass.
            "Jane.Doe@GitHub.com",
            "invoice@MyCompany.de",
            "Rechnungsnummer2026",
            "Geschäftsführung2026",
            "ПриветМир2026",
            "Annual.Report2026.pdf",
            "Order-ACME-INV12345",
            "docs2.example.com",
        ] {
            assert!(!is_suspect(t, true), "{t}");
        }
    }

    /// Generated shapes that the new allow-list rules must not let through.
    #[test]
    fn generated_passwords_still_suspect_after_allow_list_rules() {
        for p in [
            "xavgyz-7boqwe-Zymcuv", // Safari / Apple Passwords
            "bF7-kq2Rm_xZp9wTq",    // Chrome-like with - and _
            "aZ9kQmLp2Rt7Xw3B",     // plain mixed letters and digits
            "k7@Qp.2xLm9vR",        // not an email
            "/Kx9#pQ2mLr7",         // not a path
            "Qp2xLm9vR.pdfx",       // not a known extension
            "$wq2Lz9xR!",           // not an env path
            // Found by the PR #16 review: a prefix or suffix must not excuse them.
            "Qzx7Rtu2Vmn9KLP4",
            "Qp2xLm9vR.pdf",
            "~/k7#Qp!2xLm9vR",
            "qz.vn/K7!xP2m",
            "github.com/xK9#pQ2!mL",
            "%APPDATA%/k7#Qp!2xLm9vR",
            // Second review pass.
            "QZXrtu7VMNklp42",
            "aB7#cD2#eF9#Gh",
            "aB7-cD2-eF9-Gh",
            "%Qp2xLm9vR7%",
            "$7QZX92RTU4VMN",
            "~/Qp2x/Lm9vR",
            "qz.vn/Qp2x/Lm9vR",
            // Third review pass: generated passphrases (Bitwarden, 1Password).
            "Cabin-Lemon-Tulip7",
            "Cabin_Lemon_Tulip_Ocean4",
            "cabin.Lemon.tulip9",
            "2tOkB-xcMAq@iR.POttB",
            // Fourth review pass: phrases with only a number or only capitals.
            "plethora-knapsack-endnote4",
            "glimpse0-spry-schnapps",
            "Plethora-Knapsack-Endnote",
            "Gizmo_Crisp_Spry",
            "plethora-knapsack-ENDNOTE",
            "plethora,knapsack,endnote7",
        ] {
            assert!(is_suspect(p, true), "{p}");
        }
    }

    /// Random passwords as managers generate them (12-20 chars; letters and
    /// digits, with and without symbols): almost none may pass as normal text.
    #[test]
    fn random_generated_passwords_are_almost_always_suspect() {
        const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        const SYMBOLS: &[u8] = b"!#$%&*-_.@?";
        let mut seed: u64 = 0x5eed_2f16;
        let mut next = move |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % n
        };
        let (mut total, mut missed) = (0, 0);
        let mut examples: Vec<String> = Vec::new();
        for round in 0..5000 {
            let len = 12 + next(9);
            let with_symbols = round % 2 == 0;
            let pw: String = (0..len)
                .map(|_| {
                    if with_symbols && next(5) == 0 {
                        SYMBOLS[next(SYMBOLS.len())] as char
                    } else {
                        ALNUM[next(ALNUM.len())] as char
                    }
                })
                .collect();
            // A string with only 1-2 kinds of characters is not what managers
            // generate (they mix all kinds); skip those.
            let kinds = [
                pw.chars().any(|c| c.is_ascii_lowercase()),
                pw.chars().any(|c| c.is_ascii_uppercase()),
                pw.chars().any(|c| c.is_ascii_digit()),
            ];
            if kinds.iter().filter(|&&k| k).count() < 3 {
                continue;
            }
            total += 1;
            if !is_suspect(&pw, true) {
                missed += 1;
                if examples.len() < 40 {
                    examples.push(pw);
                }
            }
        }
        // At most 0.5 % slip through.
        assert!(
            missed * 200 <= total,
            "{missed} of {total} random passwords passed as normal: {examples:?}"
        );
    }

    /// Each length on its own, as the managers generate them (Chrome and Firefox
    /// 15, Bitwarden 14, KeePassXC 16-20; letters and digits, some with
    /// symbols). Averages hide the short ones, so every family has its own limit.
    #[test]
    fn each_password_length_is_almost_always_suspect() {
        const ALNUM: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        // Chrome leaves out look-alikes (l, 1, I, O, 0).
        const NO_LOOKALIKES: &str = "abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut seed: u64 = 0xabcd_ef12;
        let mut next = move |n: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % n
        };
        // (length, letters, symbols, most misses per 1000)
        let families: [(usize, &str, &str, usize); 7] = [
            (12, ALNUM, "", 10),
            (14, ALNUM, "", 5),
            (15, NO_LOOKALIKES, "", 5),
            (16, ALNUM, "", 5),
            (20, ALNUM, "", 5),
            (15, NO_LOOKALIKES, "-_.:!", 10),
            (12, ALNUM, "!#$%&*-_.@?", 10),
        ];
        for (len, letters, symbols, limit) in families {
            let letters: Vec<char> = letters.chars().collect();
            let symbols: Vec<char> = symbols.chars().collect();
            let (mut total, mut missed) = (0, 0);
            let mut examples: Vec<String> = Vec::new();
            while total < 4000 {
                let pw: String = (0..len)
                    .map(|_| {
                        if !symbols.is_empty() && next(8) == 0 {
                            symbols[next(symbols.len())]
                        } else {
                            letters[next(letters.len())]
                        }
                    })
                    .collect();
                // Managers mix all kinds; skip strings that happen to miss one.
                if !(pw.chars().any(|c| c.is_ascii_lowercase())
                    && pw.chars().any(|c| c.is_ascii_uppercase())
                    && pw.chars().any(|c| c.is_ascii_digit()))
                {
                    continue;
                }
                total += 1;
                if !is_suspect(&pw, true) {
                    missed += 1;
                    if examples.len() < 20 {
                        examples.push(pw);
                    }
                }
            }
            assert!(
                missed * 1000 <= limit * total,
                "{len} chars, symbols {symbols:?}: {missed} of {total} passed as normal: {examples:?}"
            );
        }
    }

    /// Accepted false alarm (spec section 5.5): indistinguishable from a password
    /// without context; costs one click on "Send held copy as normal text".
    #[test]
    fn mixed_order_ids_are_an_accepted_false_alarm() {
        assert!(is_suspect("Order#AB-9921c", true));
        // A lone lower-case letter next to a capital reads as noise.
        assert!(is_suspect("SKU-4711-xL", true));
        // Word codes with a number look exactly like a generated passphrase.
        assert!(is_suspect("SKU-Blue-Large42", true));
        // Two-letter words (`By`, `Id`) are too short to tell from noise.
        assert!(is_suspect("getElementById2", true));
        // A capitalised host name has the shape of a `.` passphrase.
        assert!(is_suspect("Docs2.Example.com", true));
    }
}
