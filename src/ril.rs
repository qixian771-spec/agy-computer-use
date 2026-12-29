//! Zero-bloat FlashCUA-style compact RIL (Rapid Interaction Language) micro-DSL parser.
//!
//! Supports newline and `;` separated statements (quote-aware), `#` line comments,
//! trailing `stealth` modifier, normalized `0..1000` coordinate pairs (`510,145` or `510 145`),
//! semantic element refs (`@e12`), and visible labels (`"搜索"`).

use serde::{Deserialize, Serialize};

/// Structured action produced by parsing a compact RIL script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RilAction {
    Open {
        target: String,
        #[serde(default)]
        new_lane: bool,
        #[serde(default)]
        watch: bool,
        #[serde(default)]
        isolated_profile: bool,
    },
    Bind {
        target: String,
    },
    Click {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        button: String,
        clicks: u32,
        #[serde(default)]
        stealth: bool,
    },
    Type {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default)]
        clear_first: bool,
        #[serde(default)]
        press_enter: bool,
        #[serde(default)]
        stealth: bool,
    },
    Key {
        keys: String,
        #[serde(default)]
        stealth: bool,
    },
    Scroll {
        direction: String,
        ticks: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
    },
    Drag {
        start_x: f64,
        start_y: f64,
        end_x: f64,
        end_y: f64,
    },
    Move {
        x: f64,
        y: f64,
    },
    WaitFor {
        text: String,
        timeout_ms: f64,
    },
    WaitChange {
        timeout_ms: f64,
    },
    Wait {
        seconds: f64,
    },
    Annotate {
        x: f64,
        y: f64,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    ClearAnnotations,
}

/// Split a RIL script into individual statements separated by newlines or `;` outside quotes.
fn split_statements(script: &str) -> Vec<String> {
    let mut statements = Vec::new();
    for raw_line in script.replace("\r\n", "\n").split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut buf = String::with_capacity(line.len());
        let mut in_quote: Option<char> = None;
        let mut prev_escape = false;

        for ch in line.chars() {
            if prev_escape {
                buf.push(ch);
                prev_escape = false;
                continue;
            }
            if ch == '\\' && in_quote != Some('\'') {
                buf.push(ch);
                prev_escape = true;
                continue;
            }
            if (ch == '"' || ch == '\'') && in_quote.is_none() {
                in_quote = Some(ch);
                buf.push(ch);
            } else if Some(ch) == in_quote {
                in_quote = None;
                buf.push(ch);
            } else if ch == ';' && in_quote.is_none() {
                let seg = buf.trim();
                if !seg.is_empty() && !seg.starts_with('#') {
                    statements.push(seg.to_string());
                }
                buf.clear();
            } else {
                buf.push(ch);
            }
        }
        let seg = buf.trim();
        if !seg.is_empty() && !seg.starts_with('#') {
            statements.push(seg.to_string());
        }
    }
    statements
}

/// Quote-aware POSIX-style shell tokenizer (with whitespace fallback on unclosed quotes).
fn tokenize_statement(stmt: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_quote: Option<char> = None;
    let mut chars = stmt.chars().peekable();

    while let Some(ch) = chars.next() {
        match in_quote {
            Some('\'') => {
                if ch == '\'' {
                    in_quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    in_quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek() {
                        match next {
                            '"' | '\\' | '$' | '`' => {
                                chars.next();
                                current.push(next);
                            }
                            'n' => {
                                chars.next();
                                current.push('\n');
                            }
                            't' => {
                                chars.next();
                                current.push('\t');
                            }
                            _ => current.push(ch),
                        }
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                } else if ch == '\'' || ch == '"' {
                    in_quote = Some(ch);
                    has_token = true;
                } else if ch == '\\' {
                    has_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                } else {
                    has_token = true;
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
        }
    }

    if in_quote.is_some() {
        // Mirror Python's shlex ValueError fallback gracefully.
        return stmt.split_whitespace().map(|s| s.to_string()).collect();
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// Parse a `x,y` coordinate pair (allowing optional whitespace around the comma).
fn parse_coord_pair(token: &str) -> Option<(f64, f64)> {
    let (a, b) = token.split_once(',')?;
    let x = a.trim().parse::<f64>().ok()?;
    let y = b.trim().parse::<f64>().ok()?;
    if x.is_finite() && y.is_finite() {
        Some((x, y))
    } else {
        None
    }
}

/// Parse a standalone non-negative numeric coordinate token (matches `^\d+(\.\d+)?$`).
fn parse_positive_coord(token: &str) -> Option<f64> {
    if token.is_empty() {
        return None;
    }
    let mut saw_dot = false;
    let mut saw_digit = false;
    for ch in token.chars() {
        if ch.is_ascii_digit() {
            saw_digit = true;
        } else if ch == '.' && !saw_dot && saw_digit {
            saw_dot = true;
        } else {
            return None;
        }
    }
    if !saw_digit || token.ends_with('.') {
        return None;
    }
    token.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Parse a FlashCUA-inspired compact RIL micro-DSL script into structured actions.
///
/// Examples:
/// ```text
/// open "https://www.bilibili.com"
/// fill "搜索" "AI 短视频" enter
/// wait_for "综合排序" 2000
/// click @e5; scroll down 6
/// click 510,145; type "hello" clear enter
/// ```
pub fn parse_ril_script(script: &str) -> Vec<RilAction> {
    let mut actions = Vec::new();

    for stmt in split_statements(script) {
        let toks = tokenize_statement(&stmt);
        if toks.is_empty() {
            continue;
        }
        let cmd = toks[0].to_ascii_lowercase();
        let mut rest: Vec<String> = toks[1..].to_vec();

        let mut stealth = false;
        if rest
            .last()
            .map(|t| t.eq_ignore_ascii_case("stealth"))
            .unwrap_or(false)
        {
            stealth = true;
            rest.pop();
        }

        match cmd.as_str() {
            "click" | "dclick" | "rclick" => {
                let button = if cmd == "rclick" { "right" } else { "left" }.to_string();
                let clicks = if cmd == "dclick" { 2 } else { 1 };
                let (x, y, target) = if rest.is_empty() {
                    (None, None, None)
                } else if let Some((px, py)) = parse_coord_pair(&rest[0]) {
                    (Some(px), Some(py), None)
                } else if rest.len() >= 2 {
                    if let (Some(px), Some(py)) =
                        (parse_positive_coord(&rest[0]), parse_positive_coord(&rest[1]))
                    {
                        (Some(px), Some(py), None)
                    } else {
                        (None, None, Some(rest[0].clone()))
                    }
                } else {
                    (None, None, Some(rest[0].clone()))
                };
                actions.push(RilAction::Click {
                    x,
                    y,
                    target,
                    button,
                    clicks,
                    stealth,
                });
            }
            "fill" if rest.len() >= 2 => {
                let mut clear_first = false;
                let mut press_enter = false;
                for flag in &rest[2..] {
                    match flag.to_ascii_lowercase().as_str() {
                        "clear" => clear_first = true,
                        "enter" => press_enter = true,
                        "stealth" => stealth = true,
                        _ => {}
                    }
                }
                let (x, y, target) = if let Some((px, py)) = parse_coord_pair(&rest[0]) {
                    (Some(px), Some(py), None)
                } else {
                    (None, None, Some(rest[0].clone()))
                };
                actions.push(RilAction::Type {
                    text: rest[1].clone(),
                    x,
                    y,
                    target,
                    clear_first,
                    press_enter,
                    stealth,
                });
            }
            "type" if !rest.is_empty() => {
                let mut clear_first = false;
                let mut press_enter = false;
                for flag in &rest[1..] {
                    match flag.to_ascii_lowercase().as_str() {
                        "clear" => clear_first = true,
                        "enter" => press_enter = true,
                        "stealth" => stealth = true,
                        _ => {}
                    }
                }
                actions.push(RilAction::Type {
                    text: rest[0].clone(),
                    x: None,
                    y: None,
                    target: None,
                    clear_first,
                    press_enter,
                    stealth,
                });
            }
            "key" if !rest.is_empty() => {
                actions.push(RilAction::Key {
                    keys: rest[0].clone(),
                    stealth,
                });
            }
            "scroll" => {
                let direction = rest
                    .first()
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| "down".to_string());
                let mut ticks: i32 = 5;
                let mut x = None;
                let mut y = None;
                if let Some(tok1) = rest.get(1) {
                    if let Ok(parsed) = tok1.parse::<i32>() {
                        ticks = parsed;
                    } else if let Some((px, py)) = parse_coord_pair(tok1) {
                        x = Some(px);
                        y = Some(py);
                    }
                }
                if let Some(tok2) = rest.get(2) {
                    if let Some((px, py)) = parse_coord_pair(tok2) {
                        x = Some(px);
                        y = Some(py);
                    }
                }
                actions.push(RilAction::Scroll {
                    direction,
                    ticks,
                    x,
                    y,
                });
            }
            "drag" if rest.len() >= 2 => {
                if let (Some((sx, sy)), Some((ex, ey))) =
                    (parse_coord_pair(&rest[0]), parse_coord_pair(&rest[1]))
                {
                    actions.push(RilAction::Drag {
                        start_x: sx,
                        start_y: sy,
                        end_x: ex,
                        end_y: ey,
                    });
                } else if rest.len() >= 4 {
                    if let (Ok(sx), Ok(sy), Ok(ex), Ok(ey)) = (
                        rest[0].parse::<f64>(),
                        rest[1].parse::<f64>(),
                        rest[2].parse::<f64>(),
                        rest[3].parse::<f64>(),
                    ) {
                        if sx.is_finite() && sy.is_finite() && ex.is_finite() && ey.is_finite() {
                            actions.push(RilAction::Drag {
                                start_x: sx,
                                start_y: sy,
                                end_x: ex,
                                end_y: ey,
                            });
                        }
                    }
                }
            }
            "move" if !rest.is_empty() => {
                if let Some((px, py)) = parse_coord_pair(&rest[0]) {
                    actions.push(RilAction::Move { x: px, y: py });
                } else if rest.len() >= 2 {
                    if let (Some(px), Some(py)) =
                        (parse_positive_coord(&rest[0]), parse_positive_coord(&rest[1]))
                    {
                        actions.push(RilAction::Move { x: px, y: py });
                    }
                }
            }
            "open" if !rest.is_empty() => {
                let mut new_lane = false;
                let mut watch = false;
                let mut isolated_profile = false;
                for flag in &rest[1..] {
                    match flag.to_ascii_lowercase().as_str() {
                        "new" | "lane" => new_lane = true,
                        "watch" => watch = true,
                        "isolated" | "isolated_profile" => isolated_profile = true,
                        _ => {}
                    }
                }
                actions.push(RilAction::Open {
                    target: rest[0].clone(),
                    new_lane,
                    watch,
                    isolated_profile,
                });
            }
            "bind" if !rest.is_empty() => {
                actions.push(RilAction::Bind {
                    target: rest[0].clone(),
                });
            }
            "wait_for" if !rest.is_empty() => {
                let timeout_ms = rest
                    .get(1)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .unwrap_or(2500.0);
                actions.push(RilAction::WaitFor {
                    text: rest[0].clone(),
                    timeout_ms,
                });
            }
            "wait_change" => {
                let timeout_ms = rest
                    .first()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .unwrap_or(350.0);
                actions.push(RilAction::WaitChange { timeout_ms });
            }
            "sleep" if !rest.is_empty() => {
                if let Ok(ms) = rest[0].parse::<f64>() {
                    if ms.is_finite() {
                        actions.push(RilAction::Wait {
                            seconds: ms / 1000.0,
                        });
                    }
                }
            }
            "wait" if !rest.is_empty() => {
                if let Ok(secs) = rest[0].parse::<f64>() {
                    if secs.is_finite() {
                        actions.push(RilAction::Wait { seconds: secs });
                    }
                }
            }
            "annotate" if !rest.is_empty() => {
                if let Some((px, py)) = parse_coord_pair(&rest[0]) {
                    let label = rest
                        .get(1)
                        .cloned()
                        .unwrap_or_else(|| "Target".to_string());
                    let color = rest.get(2).cloned();
                    actions.push(RilAction::Annotate {
                        x: px,
                        y: py,
                        label,
                        color,
                    });
                }
            }
            "clear_annotations" => {
                actions.push(RilAction::ClearAnnotations);
            }
            _ => {}
        }
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiline_and_semicolon_with_comments_and_quotes() {
        let script = r#"
            # Open Bilibili and search
            open "https://www.bilibili.com?a=1;b=2" new watch
            bind "WeChat"
            fill "搜索" "AI 短视频; 4K" clear enter
            wait_for "综合排序" 2000; wait_change 500
            click @e5; dclick 510,145; rclick 300 400 stealth
            type "hello \"world\"" enter stealth
            key cmd+a stealth
            scroll down 6 500,500
            drag 100,200 800,600
            move 250,350
            sleep 250; wait 1.5
            annotate 500,300 "点击这里" amber
            clear_annotations
        "#;

        let actions = parse_ril_script(script);
        assert_eq!(
            actions,
            vec![
                RilAction::Open {
                    target: "https://www.bilibili.com?a=1;b=2".into(),
                    new_lane: true,
                    watch: true,
                    isolated_profile: false,
                },
                RilAction::Bind {
                    target: "WeChat".into(),
                },
                RilAction::Type {
                    text: "AI 短视频; 4K".into(),
                    x: None,
                    y: None,
                    target: Some("搜索".into()),
                    clear_first: true,
                    press_enter: true,
                    stealth: false,
                },
                RilAction::WaitFor {
                    text: "综合排序".into(),
                    timeout_ms: 2000.0,
                },
                RilAction::WaitChange { timeout_ms: 500.0 },
                RilAction::Click {
                    x: None,
                    y: None,
                    target: Some("@e5".into()),
                    button: "left".into(),
                    clicks: 1,
                    stealth: false,
                },
                RilAction::Click {
                    x: Some(510.0),
                    y: Some(145.0),
                    target: None,
                    button: "left".into(),
                    clicks: 2,
                    stealth: false,
                },
                RilAction::Click {
                    x: Some(300.0),
                    y: Some(400.0),
                    target: None,
                    button: "right".into(),
                    clicks: 1,
                    stealth: true,
                },
                RilAction::Type {
                    text: "hello \"world\"".into(),
                    x: None,
                    y: None,
                    target: None,
                    clear_first: false,
                    press_enter: true,
                    stealth: true,
                },
                RilAction::Key {
                    keys: "cmd+a".into(),
                    stealth: true,
                },
                RilAction::Scroll {
                    direction: "down".into(),
                    ticks: 6,
                    x: Some(500.0),
                    y: Some(500.0),
                },
                RilAction::Drag {
                    start_x: 100.0,
                    start_y: 200.0,
                    end_x: 800.0,
                    end_y: 600.0,
                },
                RilAction::Move { x: 250.0, y: 350.0 },
                RilAction::Wait { seconds: 0.25 },
                RilAction::Wait { seconds: 1.5 },
                RilAction::Annotate {
                    x: 500.0,
                    y: 300.0,
                    label: "点击这里".into(),
                    color: Some("amber".into()),
                },
                RilAction::ClearAnnotations,
            ]
        );
    }

    #[test]
    fn parses_fill_with_coords_and_empty_string() {
        let actions = parse_ril_script(r#"fill 420,180 "" clear; fill 12 "next" stealth enter"#);
        assert_eq!(
            actions,
            vec![
                RilAction::Type {
                    text: "".into(),
                    x: Some(420.0),
                    y: Some(180.0),
                    target: None,
                    clear_first: true,
                    press_enter: false,
                    stealth: false,
                },
                RilAction::Type {
                    text: "next".into(),
                    x: None,
                    y: None,
                    target: Some("12".into()),
                    clear_first: false,
                    press_enter: true,
                    stealth: true,
                },
            ]
        );
    }

    #[test]
    fn parses_defaults_and_edge_cases() {
        let script = "scroll\r\nwait_change\r\nwait_for 'Done'\r\nannotate 10,20\r\nclick\r\nopen example.com lane isolated";
        let actions = parse_ril_script(script);
        assert_eq!(
            actions,
            vec![
                RilAction::Scroll {
                    direction: "down".into(),
                    ticks: 5,
                    x: None,
                    y: None,
                },
                RilAction::WaitChange { timeout_ms: 350.0 },
                RilAction::WaitFor {
                    text: "Done".into(),
                    timeout_ms: 2500.0,
                },
                RilAction::Annotate {
                    x: 10.0,
                    y: 20.0,
                    label: "Target".into(),
                    color: None,
                },
                RilAction::Click {
                    x: None,
                    y: None,
                    target: None,
                    button: "left".into(),
                    clicks: 1,
                    stealth: false,
                },
                RilAction::Open {
                    target: "example.com".into(),
                    new_lane: true,
                    watch: false,
                    isolated_profile: true,
                },
            ]
        );
    }

    #[test]
    fn handles_unclosed_quotes_and_invalid_commands_without_panicking() {
        let script = r#"
            unknown_cmd foo bar
            sleep not_a_number
            wait NaN
            click "unclosed
            drag 1,2 3,4
        "#;
        let actions = parse_ril_script(script);
        assert_eq!(actions.len(), 2);
        assert_eq!(
            actions[0],
            RilAction::Click {
                x: None,
                y: None,
                target: Some("\"unclosed".into()),
                button: "left".into(),
                clicks: 1,
                stealth: false,
            }
        );
        assert_eq!(
            actions[1],
            RilAction::Drag {
                start_x: 1.0,
                start_y: 2.0,
                end_x: 3.0,
                end_y: 4.0,
            }
        );
    }

    #[test]
    fn serde_roundtrip_works() {
        let actions = parse_ril_script("open https://example.com; click @e1; clear_annotations");
        let json = serde_json::to_string(&actions).expect("serialize");
        let back: Vec<RilAction> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(actions, back);
    }
}
