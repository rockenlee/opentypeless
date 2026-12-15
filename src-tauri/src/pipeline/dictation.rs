//! Conservative formatting for ordinary dictation. Leave selection edits, agent
//! instructions and the original transcript in history untouched.

mod domain;

use std::net::Ipv4Addr;

fn digit(c: char) -> Option<char> {
    match c {
        '0'..='9' => Some(c),
        '０'..='９' => char::from_digit(c as u32 - '０' as u32, 10),
        '〇' => Some('0'),
        '幺' => Some('1'),
        _ => "零一二三四五六七八九"
            .chars()
            .position(|d| d == c)
            .and_then(|i| char::from_digit(i as u32, 10)),
    }
}

fn gap(c: char) -> bool {
    matches!(c, ' ' | '\t' | '　')
}

fn strip_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    s.get(..word.len())?
        .eq_ignore_ascii_case(word)
        .then(|| &s[word.len()..])
}

// Only parse conventional Chinese hundreds and tens. Incomplete forms
// such as 一百二 are ambiguous, so let validation reject the whole octet.
fn chinese_number(s: &str) -> Option<u16> {
    let mut chars = s.chars().peekable();
    let units = |c| digit(c).and_then(|d| d.to_digit(10)).map(|d| d as u16);
    let first = chars.next()?;
    let mut value = 0;
    let tens = if chars.peek() == Some(&'百') {
        chars.next();
        value = units(first)? * 100;
        match chars.next() {
            None => return Some(value),
            Some('零') => {
                let last = units(chars.next()?)?;
                return (chars.next().is_none() && last > 0).then_some(value + last);
            }
            Some(c) => {
                let n = units(c)?;
                if n == 0 || chars.next()? != '十' {
                    return None;
                }
                n
            }
        }
    } else if first == '十' {
        1
    } else {
        if chars.next()? != '十' {
            return None;
        }
        units(first)?
    };
    value += tens * 10;
    if let Some(c) = chars.next() {
        value += units(c)?;
    }
    chars.next().is_none().then_some(value)
}

// ASR sometimes emits individual digits or short spoken numbers instead of
// numerals. Only use the converted form after verifying the complete address.
fn number(s: &str, join_digits: bool) -> Option<(&str, String)> {
    const WORDS: &[&str] = &[
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
    ];
    let mut digits = String::new();
    let mut tail = s.trim_start_matches(gap);
    let chinese = tail
        .split(|c| digit(c).is_none() && !matches!(c, '十' | '百'))
        .next()?;
    if chinese.contains(['百', '十']) {
        let value = chinese_number(chinese)
            .map(|n| n.to_string())
            .unwrap_or_default();
        return Some((&tail[chinese.len()..], value));
    }
    for c in tail.chars() {
        let Some(n) = digit(c) else { break };
        digits.push(n);
        tail = &tail[c.len_utf8()..];
    }
    if !digits.is_empty() {
        // Only join isolated, explicitly dictated digits before another
        // separator. Never absorb the next number after a complete IP.
        if join_digits && digits.len() == 1 {
            let original = tail;
            loop {
                let next = tail.trim_start_matches(gap);
                let mut chars = next.chars();
                let Some(c) = chars.next() else { break };
                let Some(n) = digit(c) else { break };
                if chars.next().and_then(digit).is_some() {
                    break;
                }
                digits.push(n);
                tail = &next[c.len_utf8()..];
            }
            // "step 1 2.3.4.5" is a list item followed by a literal address.
            let separator = tail.trim_start_matches(gap);
            if !separator.starts_with('点') && strip_word(separator, "dot").is_none() {
                tail = original;
                digits.truncate(1);
            }
        }
        return Some((tail, digits));
    }
    // Read separated English digit names, e.g. "one nine two".
    loop {
        let next = tail.trim_start_matches(gap);
        let word = next.split(|c: char| !c.is_ascii_alphabetic()).next()?;
        let Some(n) = WORDS.iter().position(|w| word.eq_ignore_ascii_case(w)) else {
            break;
        };
        if n >= 10 && !digits.is_empty() {
            break;
        }
        digits.push_str(&n.to_string());
        tail = &next[word.len()..];
        if n >= 10 {
            break;
        }
    }
    (!digits.is_empty()).then_some((tail, digits))
}

// Consume the entire numeric sequence, even if invalid. Retrying a suffix of a
// five-part sequence or of an out-of-range octet could invent a valid address.
fn address(s: &str) -> Option<(&str, Option<String>)> {
    let (mut tail, mut ip) = number(s, true)?;
    let mut groups = 1;
    loop {
        let sep = tail.trim_start_matches(gap);
        let next = sep
            .strip_prefix(['.', '点', '．', '。'])
            .or_else(|| strip_word(sep, "dot"));
        if let Some((rest, digits)) = next.and_then(|n| number(n, groups < 3)) {
            groups += 1;
            ip.push('.');
            ip.push_str(&digits);
            tail = rest;
        } else {
            let valid = !sep.starts_with('点')
                && !tail.starts_with(|c: char| c.is_ascii_alphanumeric())
                && ip.parse::<Ipv4Addr>().is_ok();
            return Some((tail, valid.then_some(ip)));
        }
    }
}

const SYMBOLS: &[(&str, &str)] = &[
    ("双横线", "--"),
    ("双横杠", "--"),
    ("double dash", "--"),
    ("下划线", "_"),
    ("下横线", "_"),
    ("underscore", "_"),
    ("中横线", "-"),
    ("中划线", "-"),
    ("短横线", "-"),
    ("横线", "-"),
    ("横杠", "-"),
    ("连字符", "-"),
    ("hyphen", "-"),
    ("dash", "-"),
];

// Only treat "dash" as a delimiter when dictating an identifier.
fn dash_context(prefix: &str, id: &str) -> bool {
    let context = prefix.trim_end_matches(gap);
    let label = context
        .rsplit(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    [
        "api", "web", "http", "https", "x", "user", "app", "git", "dev", "prod", "test", "server",
    ]
    .iter()
    .any(|w| id.eq_ignore_ascii_case(w))
        || id.contains(|c: char| c.is_ascii_digit())
        || ["-", "_", "主机名", "字段", "域名", "变量名"]
            .iter()
            .any(|w| context.ends_with(w))
        || ["host", "hostname", "header", "field", "key"]
            .iter()
            .any(|w| label.eq_ignore_ascii_case(w))
}

// Only infer misheard double dashes with a CLI label. In particular,
// "double-click", literal "--double-..." options and quoted names must survive.
fn misheard_option<'a>(before: &str, s: &'a str) -> Option<&'a str> {
    let joined = strip_word(s, "double-");
    let tail = joined
        .or_else(|| s.strip_prefix("装横线"))
        .or_else(|| s.strip_prefix("装横杠"))?;
    let label = before.trim_end_matches(|c| gap(c) || matches!(c, '，' | ',' | '：' | ':'));
    let english = label
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .next()?;
    let chinese = label.ends_with("参数") || label.ends_with("选项");
    if joined.is_none() {
        // 装 is also a verb. Require the Chinese label and an ASCII option.
        let name = tail.trim_start_matches(gap);
        return (chinese && name.starts_with(|c: char| c.is_ascii_alphabetic())).then_some(name);
    }
    if !chinese
        && !(before.ends_with(gap)
            && (english.eq_ignore_ascii_case("flag") || english.eq_ignore_ascii_case("option")))
    {
        return None;
    }
    let name = tail
        .split(|c: char| c.is_whitespace() || "，。！？,!?;；=".contains(c))
        .next()?
        .trim_end_matches('.');
    matches!(
        name,
        "dry-run" | "no-color" | "log-level" | "output-dir" | "help" | "version"
    )
    .then_some(tail)
}

fn symbol<'a>(before: &str, s: &'a str, polish: bool) -> Option<(&'static str, &'a str)> {
    if polish {
        if let Some(name) = misheard_option(before, s) {
            return Some(("--", name));
        }
    }
    let (word, sign, tail) = SYMBOLS
        .iter()
        .find_map(|&(word, sign)| strip_word(s, word).map(|t| (word, sign, t)))?;
    let right = tail.trim_start_matches(gap);
    if !right.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    // An English separator must be a complete word, never part of "dashboard".
    if word.is_ascii() && (!before.is_empty() && !before.ends_with(gap) || !tail.starts_with(gap)) {
        return None;
    }
    let left = before.trim_end_matches(gap);
    let id = left.rsplit(|c: char| !c.is_ascii_alphanumeric()).next()?;
    if word.is_ascii()
        && [
            "a",
            "an",
            "the",
            "add",
            "use",
            "insert",
            "type",
            "say",
            "write",
            "with",
            "without",
            "word",
            "character",
            "symbol",
            "called",
        ]
        .iter()
        .any(|w| id.eq_ignore_ascii_case(w))
    {
        return None;
    }
    if word.is_ascii() {
        let next = right.split(|c: char| !c.is_ascii_alphanumeric()).next()?;
        if ["is", "was", "were", "are", "means", "here", "there"]
            .iter()
            .any(|w| next.eq_ignore_ascii_case(w))
        {
            return None;
        }
    }
    if (sign != "--" && id.is_empty())
        || (word == "dash" && !dash_context(&left[..left.len() - id.len()], id))
    {
        return None;
    }
    Some((sign, right))
}

// Chinese ASR may omit the space after "IP". Don't rewrite numeric suffixes of
// arbitrary identifiers, such as "skip192".
fn address_boundary(out: &str) -> bool {
    if !out.ends_with(|c: char| c.is_ascii_alphanumeric()) {
        return true;
    }
    match out.strip_suffix("IP").or_else(|| out.strip_suffix("ip")) {
        Some(prefix) => !prefix.ends_with(|c: char| c.is_ascii_alphanumeric()),
        None => false,
    }
}

pub(super) fn normalize(mut text: &str, polish: bool, dictionary: &[String]) -> String {
    let mut out = String::with_capacity(text.len());
    while let Some(c) = text.chars().next() {
        let standalone = address_boundary(&out);
        if let Some((tail, ip)) =
            (digit(c).is_some() || c == '十' || (c.is_ascii_alphabetic() && standalone))
                .then(|| address(text))
                .flatten()
        {
            let original = &text[..text.len() - tail.len()];
            out.push_str(if standalone {
                ip.as_deref().unwrap_or(original)
            } else {
                original
            });
            text = tail;
        } else if let Some((sign, tail)) = symbol(&out, text, polish) {
            if sign != "--" {
                out.truncate(out.trim_end_matches(gap).len());
            }
            out.push_str(sign);
            text = tail;
        } else {
            out.push(c);
            text = &text[c.len_utf8()..];
        }
    }
    domain::restore(out, dictionary)
}

fn tokens(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-' | '_'))
        .map(|word| word.trim_matches('.'))
}

fn technical_tokens(s: &str) -> impl Iterator<Item = &str> {
    tokens(s).filter(|word| {
        strip_word(word, "ip")
            .unwrap_or(word)
            .parse::<Ipv4Addr>()
            .is_ok()
            || domain::is_host(word)
            || (word.contains(['-', '_']) && word.contains(|c: char| c.is_ascii_alphanumeric()))
    })
}

// Also compare numeric values and attached option arguments. The basic
// token iterator ends at ':' and '=' and would otherwise miss those edits.
fn option_values(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_ascii_graphic() || matches!(c, ',' | ';' | '!' | '?' | '(' | ')' | '`'))
        .map(|part| part.trim_end_matches('.'))
        .filter(|part| part.starts_with('-') && part.contains('='))
}

// Protect numeric fields in technical text without rejecting ordinary list
// formatting (e.g. 首先 and 然后 becoming numbered bullets).
fn numbers(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_ascii_digit() && c != ':')
        .map(|part| part.trim_matches(':'))
        .filter(|s| !s.is_empty())
}

// Compare both ways. Matching just a subsequence would permit the model to
// invent extra flags or addresses after all the original ones.
pub(super) fn preserves_technical_tokens(source: &str, result: &str) -> bool {
    if !technical_tokens(source).eq(technical_tokens(result))
        || !option_values(source).eq(option_values(result))
    {
        return false;
    }
    let has_numeric_fields = technical_tokens(source).next().is_some()
        || source.contains("端口")
        || source
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| word.eq_ignore_ascii_case("port"))
        || numbers(source).any(|n| n.contains(':'));
    !has_numeric_fields || numbers(source).eq(numbers(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_spoken_addresses_and_identifiers_once() {
        for (input, expected) in [
            ("api dash server", "api-server"),
            ("ping ten dot zero dot zero dot twelve", "ping 10.0.0.12"),
            ("IP 一百九十二点一百六十八点零点一", "IP 192.168.0.1"),
            ("十点零点一百零一点二百五十五", "10.0.101.255"),
            ("IP 1 9 2 点 1 6 8 点 0 点 1", "IP 192.168.0.1"),
            ("把 IP 设为 192 点 168 点 0 点 8", "把 IP 设为 192.168.0.8"),
            ("IP 一九二点一六八点零点幺", "IP 192.168.0.1"),
            ("IP一九二点一六八点零点幺", "IP192.168.0.1"),
            (
                "Set the IP to ten dot zero dot zero dot one",
                "Set the IP to 10.0.0.1",
            ),
            (
                "one nine two dot one six eight dot zero dot ONE",
                "192.168.0.1",
            ),
            (
                "Use IP 10 dot 0 dot 0 dot 42 on port 443",
                "Use IP 10.0.0.42 on port 443",
            ),
            (
                "连到１９２．１６８。0 Dot ２:8080。",
                "连到192.168.0.2:8080。",
            ),
            ("主机名 api 横杠 gateway 横杠 02", "主机名 api-gateway-02"),
            (
                "字段 user 下划线 id，参数 双横线 dry 横线 run",
                "字段 user_id，参数 --dry-run",
            ),
            (
                "Set X hyphen Request hyphen ID to abc underscore 01",
                "Set X-Request-ID to abc_01",
            ),
            (
                "  host API dash service，字段user下划线id\n",
                "  host API-service，字段user_id\n",
            ),
        ] {
            assert_eq!(normalize(input, false, &[]), expected);
            assert_eq!(normalize(expected, false, &[]), expected);
        }
    }

    #[test]
    fn leave_ambiguous_and_formatted_text_alone() {
        for input in [
            "今天三点半，版本 1.2.3，价格 3.14",
            "IP 256 点 0 点 1 点 3",
            "ping 10.0.0.1 2 times",
            "step 1 2.3.4.5",
            "skip192点168点0点1",
            "1 点 2 点 3 点 4 点 5",
            "请在标题下画一条横线",
            "I like the dashboard and the dash was fast",
            "The word hyphen is interesting",
            "一百二点一百六十八点零点一",
            "10 点 0 点 0 点 256",
            "X-Request-ID: 001",
            "他叫 Eleven，明天十点见",
            "二百五十六点零点零点一",
            "Type a hyphen here",
            "A double dash here",
            "one dot two dot three dot four dot five",
            "one point two two",
            "git checkout feature/api-v2_1 --",
            "参考 [2001:db8::1]:8080 和 192.0.2.1/24",
            "A\n横线 B",
            "abc192点168点0点1",
            "1点2点3点4点半",
        ] {
            assert_eq!(normalize(input, false, &[]), input);
        }
    }

    #[test]
    fn repair_misheard_flags_only_when_polishing_with_a_cli_label() {
        for (input, expected) in [
            ("加上参数装横线dry横线run", "加上参数--dry-run"),
            ("请用选项：装横杠 verbose", "请用选项：--verbose"),
            ("Add the flag double-dry-run.", "Add the flag --dry-run."),
            ("Use option DOUBLE-no-color", "Use option --no-color"),
            ("参数 double-log-level=info", "参数 --log-level=info"),
        ] {
            assert_eq!(normalize(input, true, &[]), expected);
            assert_eq!(normalize(expected, true, &[]), expected);
            assert_ne!(normalize(input, false, &[]), expected);
        }
        for input in [
            "安装横线组件",
            "装横杠 test",
            "参数装横线一条",
            "Use double-dry-run",
            "flag double-click",
            "flag double-check",
            "flag --double-help",
            "flag double-help-a",
            "option double-version.json",
            "flag double-help/docs",
            "flag 'double-help'",
            "my_flag double-help",
            "a double-buffer",
        ] {
            assert_eq!(normalize(input, true, &[]), input);
        }
    }

    #[test]
    fn reject_invented_tokens_and_changed_values() {
        for (raw, output) in [
            ("双横线债横线润", "--debt --profit"),
            ("IP 不确定", "IP 10.0.0.1"),
            ("--dry-run", "--dry-run --extra"),
            ("host 10.0.0.8:8080", "host 10.0.0.8:9090"),
            ("--port=8080", "--port=80"),
            ("--port 8080", "--port 80"),
            ("10.0.0.8:8080", "10.0.0.8 8080"),
            ("端口是 80", "端口是 8080"),
            ("--format=json", "--format=xml"),
            ("时间为 14:30", "时间为 14:00"),
            ("主机名 web 二杠 server", "主机名 web-2-server"),
        ] {
            assert!(
                !preserves_technical_tokens(raw, output),
                "{raw} -> {output}"
            );
        }
        assert!(preserves_technical_tokens(
            "使用--port=8080，然后看 seller logs",
            "使用 --port=8080，然后看 server logs。"
        ));
        assert!(preserves_technical_tokens(
            "明天3:30p.m.",
            "明天 3:30 p.m.。"
        ));
    }

    #[test]
    fn guard_complete_tokens_including_duplicates() {
        let src = "设置 api-GW_01 的 IP 为 10.0.0.1。";
        assert!(preserves_technical_tokens(
            src,
            "Set api-GW_01 to 10.0.0.1."
        ));
        assert!(!preserves_technical_tokens(src, "api-GW_01 10.0.0.10"));
        assert!(!preserves_technical_tokens(src, "api-gw-01 10.0.0.1"));
        assert!(!preserves_technical_tokens(
            "--dry-run --dry-run",
            "--dry-run"
        ));
        assert!(preserves_technical_tokens("你好呀", "你好。"));
        assert!(preserves_technical_tokens(
            "首先写文档，然后开会",
            "1. 写文档\n2. 开会"
        ));
    }
}
