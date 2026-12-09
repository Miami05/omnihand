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
        && b[..2].iter().all(u8::is_ascii_alphabetic)
        && b[2..4].iter().all(u8::is_ascii_digit)
        && b[4..].iter().all(u8::is_ascii_alphanumeric)
}

fn is_ups_tracking(s: &str) -> bool {
    s.len() == 18 && s.starts_with("1Z") && s[2..].chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_path(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('/')
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

/// Clearly-not-a-password shapes: URLs, emails, ids, paths, versions, numbers.
fn on_allow_list(t: &str) -> bool {
    t.chars().any(char::is_whitespace)
        || t.contains("://")
        || t.split_once('@')
            .is_some_and(|(_, host)| host.contains('.'))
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
    if h < 3.0 || h * (len as f64) < 32.0 {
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
    if !symbol && has_lower_run(t, 5) {
        return false;
    }
    true
}

/// True if the text has `n` lower-case letters in a row.
fn has_lower_run(t: &str, n: usize) -> bool {
    let mut run = 0;
    for c in t.chars() {
        if c.is_lowercase() {
            run += 1;
            if run >= n {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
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

    /// Accepted false alarm (spec section 5.5): indistinguishable from a password
    /// without context; costs one click on "Send held copy as normal text".
    #[test]
    fn mixed_order_ids_are_an_accepted_false_alarm() {
        assert!(is_suspect("Order#AB-9921c", true));
    }
}
