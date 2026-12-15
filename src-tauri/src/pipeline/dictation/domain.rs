//! Recover spoken hostnames without treating ordinary UI clicks as dots.
use super::{gap, strip_word};

fn label_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-'
}

fn valid_label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.chars().all(label_char)
}

// Deliberately conservative for dictation. A file extension, version or
// arbitrary list of English words isn't enough to infer a host.
fn strong_suffix(s: &str) -> bool {
    ["com", "net", "org", "cn", "edu", "gov"]
        .iter()
        .any(|tld| s.eq_ignore_ascii_case(tld))
}

fn common_suffix(s: &str) -> bool {
    strong_suffix(s)
        || [
            "io", "ai", "dev", "app", "co", "tech", "info", "cloud", "me", "xyz", "cc", "uk", "jp",
            "hk", "tw", "us", "de",
        ]
        .iter()
        .any(|tld| s.eq_ignore_ascii_case(tld))
}

pub(super) fn is_host(s: &str) -> bool {
    s.len() <= 253
        && s.rsplit_once('.')
            .is_some_and(|(_, suffix)| common_suffix(suffix))
        && s.split('.').all(valid_label)
}

#[cfg(target_os = "macos")]
fn pinyin(label: &str) -> Option<String> {
    use objc2_foundation::{
        NSString, NSStringTransformMandarinToLatin, NSStringTransformStripCombiningMarks,
    };
    // SAFETY: Both Foundation constants are immutable, process-lifetime NSStrings.
    let (latin, plain) = unsafe {
        (
            NSStringTransformMandarinToLatin,
            NSStringTransformStripCombiningMarks,
        )
    };
    let value = NSString::from_str(label)
        .stringByApplyingTransform_reverse(latin, false)?
        .stringByApplyingTransform_reverse(plain, false)?;
    Some(value.to_string().replace(' ', "").to_ascii_lowercase())
}

#[cfg(not(target_os = "macos"))]
fn pinyin(_: &str) -> Option<String> {
    None
}

fn han(c: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&c) && c != '点'
}

fn separator(s: &str) -> Option<(&str, bool)> {
    if let Some(rest) = s.strip_prefix(['.', '．']) {
        return rest.starts_with(label_char).then_some((rest, false));
    }
    let marker = s.trim_start_matches(gap);
    let marker = marker
        .strip_prefix([',', '，', '、'])
        .unwrap_or(marker)
        .trim_start_matches(gap);
    let rest = if let Some(rest) = marker.strip_prefix('点') {
        rest
    } else {
        // English "dot" has to be a separate word on both sides.
        if marker.len() == s.len() {
            return None;
        }
        strip_word(marker, "dot").filter(|r| r.starts_with(gap))?
    };
    Some((rest.trim_start_matches(gap), true))
}

fn spoken_host<'a>(s: &'a str, dictionary: &[String]) -> Option<(&'a str, String)> {
    let mut rest = s;
    let mut labels = Vec::new();
    let mut spoken = 0;
    let mut comma = false;
    let mut comma_after_first = false;
    loop {
        let label = if rest.starts_with(han) {
            &rest[..rest.find(|c| !han(c)).unwrap_or(rest.len())]
        } else {
            &rest[..rest.find(|c| !label_char(c)).unwrap_or(rest.len())]
        };
        if label.is_empty() || label.len() > 63 || labels.len() >= 127 {
            return None;
        }
        labels.push(label);
        rest = &rest[label.len()..];
        let Some((next, is_spoken)) = separator(rest) else {
            break;
        };
        let paused = rest[..rest.len() - next.len()].contains([',', '，', '、']);
        // A new click instruction after a complete host is a separate clause.
        if paused && strong_suffix(label) && next.starts_with(han) {
            break;
        }
        comma |= paused;
        comma_after_first |= paused && labels.len() == 1;
        spoken += usize::from(is_spoken);
        rest = next;
    }
    if spoken == 0 || rest.starts_with(['_', '@']) || rest.starts_with("..") {
        return None;
    }
    let (suffix, head) = labels.split_last()?;
    if !common_suffix(suffix) {
        return None;
    }
    // One "点" before an existing link can mean "打开 App，点 example.com".
    // UI labels such as "AI" and "App" are also real TLDs. Require more
    // evidence when all the separators in a short phrase are spoken.
    let strong_suffix = strong_suffix(suffix);
    if spoken == head.len()
        && !strong_suffix
        && (comma
            || ["ai", "app", "me", "us"]
                .iter()
                .any(|tld| suffix.eq_ignore_ascii_case(tld)))
    {
        return None;
    }
    let (base, subdomains) = head.split_last()?;
    if !subdomains.iter().all(|s| valid_label(s)) {
        return None;
    }
    let mut host = subdomains.join(".");
    if !host.is_empty() {
        host.push('.');
    }
    let romanized = if base.starts_with(han) {
        Some(pinyin(base)?)
    } else {
        None
    };
    let name = format!("{}.{suffix}", romanized.as_deref().unwrap_or(base));
    let known = || {
        dictionary
            .iter()
            .any(|word| word.eq_ignore_ascii_case(&name))
    };
    // Never infer a Chinese brand's domain from pinyin alone. Also require
    // dictionary evidence for a single spoken dot in a partly formed host.
    if romanized.is_some() && !known() {
        return None;
    }
    if spoken == 1
        && (comma || !subdomains.is_empty() || !strong_suffix)
        && (comma_after_first || subdomains.len() < 2 || !known())
    {
        return None;
    }
    host.push_str(&name);
    host.make_ascii_lowercase();
    is_host(&host).then_some((rest, host))
}

fn can_start(before: &str) -> bool {
    if before.ends_with("://") {
        return true;
    }
    if before.ends_with(|ch| label_char(ch) || matches!(ch, '.' | '_' | '@' | '/')) {
        return false;
    }
    // Don't retry a suffix of a rejected chain, e.g. inside an email or path.
    let prev = before.trim_end_matches(gap);
    !prev.ends_with('点')
        && !prev.as_bytes().last_chunk::<3>().is_some_and(|end| {
            end.eq_ignore_ascii_case(b"dot")
                && (prev.len() == 3 || prev[..prev.len() - 3].ends_with(gap))
        })
}

pub(super) fn restore(text: String, dictionary: &[String]) -> String {
    if !text.contains('点')
        && !text
            .as_bytes()
            .windows(3)
            .any(|b| b.eq_ignore_ascii_case(b"dot"))
    {
        return text;
    }
    let mut rest = text.as_str();
    let mut out = String::with_capacity(text.len());
    while let Some(c) = rest.chars().next() {
        if c.is_ascii_alphabetic() && can_start(&out) {
            if let Some((tail, host)) = spoken_host(rest, dictionary) {
                out.push_str(&host);
                rest = tail;
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::{normalize, preserves_technical_tokens};

    #[test]
    fn spoken_hosts_are_formatted_once_without_touching_paths() {
        for (input, expected) in [
            (
                "好，请打开 Portal，点 AI，点 example.com。",
                "好，请打开 portal.ai.example.com。",
            ),
            ("Portal点AI点Example点COM", "portal.ai.example.com"),
            ("Portal, 点 AI, 点 Example.com", "portal.ai.example.com"),
            ("Portal dot AI DOT Example.com.", "portal.ai.example.com."),
            (
                "https://API-2 点 Test 点 example.cn:8443/Case?q=X",
                "https://api-2.test.example.cn:8443/Case?q=X",
            ),
            ("打开 Example 点 com", "打开 example.com"),
            (
                "Web 横杠 01 点 test 点 example.org",
                "web-01.test.example.org",
            ),
        ] {
            for polish in [false, true] {
                assert_eq!(normalize(input, polish, &[]), expected, "{input}");
                assert_eq!(normalize(expected, polish, &[]), expected);
            }
        }
    }

    #[test]
    fn use_known_domains_for_partly_formatted_subdomains() {
        let dict = ["example.com".to_owned()];
        for input in ["Portal.AI，点 example.com", "Portal 点 ai.example.com"] {
            assert_eq!(normalize(input, true, &dict), "portal.ai.example.com");
            assert_eq!(normalize(input, true, &[]), input);
        }
        for click in ["打开 App，点 example.com", "打开 App，点 ai.example.com"] {
            assert_eq!(normalize(click, true, &dict), click);
        }
        assert_eq!(
            normalize("打开 Portal，点 AI，点 example.com，点设置", true, &dict),
            "打开 portal.ai.example.com，点设置"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn require_the_whole_romanized_name_and_suffix_in_the_dictionary() {
        let input = "好，请打开 Portal 点 AI 点小米点 com。";
        for polish in [false, true] {
            assert_eq!(
                normalize(input, polish, &["XiaoMi.COM".into()]),
                "好，请打开 portal.ai.xiaomi.com。"
            );
            for word in ["小米", "xiaomi", "xiaomi.net", "otherxiaomi.com", "mi.com"] {
                assert_eq!(normalize(input, polish, &[word.into()]), input);
            }
        }
    }

    #[test]
    fn leave_ui_clicks_and_incomplete_or_invalid_addresses_alone() {
        for input in [
            "打开 Portal，点 AI，点设置。",
            "打开 App，点 example.com",
            "打开 App 点 example.com",
            "打开 App，点 AI，点 App",
            "打开 App 点 AI 点 App",
            "点 AI，再点设置",
            "三点开会，版本 3.14",
            "Portal 点 AI",
            "Portal，点 AI，点 example.json",
            "user@Portal 点 AI 点 example 点 com",
            "https://example.com/Portal dot AI dot Example dot com",
            "x_Portal 点 AI 点 example 点 com",
            "-Portal点AI点example点com",
            "Portal 点 AI 点 example-.com",
            "Portal 点 AI 点 example.com_suffix",
            "https://Portal.AI.Example.COM:443/Case",
            "Portal dot AI dotnet",
            "Portal 点 AI 点\nExample.com",
        ] {
            assert_eq!(normalize(input, true, &[]), input, "{input}");
        }
    }

    #[test]
    fn protect_the_entire_hostname_across_polish() {
        let src = "打开 portal.ai.example.com。";
        assert!(preserves_technical_tokens(
            src,
            "请打开 portal.ai.example.com"
        ));
        for changed in [
            "打开 Portal，点 AI，点 example.com。",
            "打开 example.com",
            "打开 portal.a1.example.com",
            "打开 portal.ai.example.com.cn",
            "portal.ai.example.com portal.ai.example.com",
            "请打开网站",
        ] {
            assert!(!preserves_technical_tokens(src, changed), "{changed}");
        }
    }
}
