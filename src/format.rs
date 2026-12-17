use crate::types::{GitHubIssue, GitHubLabel, GitHubNotification};
use std::time::{SystemTime, UNIX_EPOCH};

#[allow(dead_code)]
const DETAIL_TEMPLATE: &str = include_str!("../templates/issue-detail.html");
#[allow(dead_code)]
const COMMENT_TEMPLATE: &str = include_str!("../templates/issue-comment.html");

const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub const MINUTE_MS: i64 = 60 * 1000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// Howard Hinnant's civil-from-days / days-from-civil algorithm (UTC).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    let hh: i64 = s[11..13].parse().ok()?;
    let mm: i64 = s[14..16].parse().ok()?;
    let ss: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let days = days_from_civil(y, m, d);
    let secs = days * 86400 + hh * 3600 + mm * 60 + ss;
    Some(secs * 1000)
}

pub fn format_date_days_ago(days_ago: i64, now: i64) -> String {
    let target_ms = now - days_ago * DAY_MS;
    let days = target_ms.div_euclid(DAY_MS);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_readable_utc(date_string: &str) -> String {
    let Some(ms) = parse_rfc3339_ms(date_string) else {
        return date_string.to_string();
    };
    let days = ms.div_euclid(DAY_MS);
    let rem = ms.rem_euclid(DAY_MS) / 1000;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

pub fn format_compact_issue_date(date_string: &str, now: i64) -> String {
    let Some(ts) = parse_rfc3339_ms(date_string) else {
        return String::new();
    };
    let diff = (now - ts).max(0);
    if diff < MINUTE_MS {
        return "now".to_string();
    }
    if diff < HOUR_MS {
        return format!("{}m", diff / MINUTE_MS);
    }
    if diff < DAY_MS {
        return format!("{}h", diff / HOUR_MS);
    }
    if diff < 2 * DAY_MS {
        return "1d".to_string();
    }
    let (y, m, d) = civil_from_days(ts.div_euclid(DAY_MS));
    let (now_y, _, _) = civil_from_days(now.div_euclid(DAY_MS));
    let month = MONTHS_SHORT.get((m as usize).saturating_sub(1)).copied().unwrap_or("Jan");
    if y == now_y {
        format!("{month} {d}")
    } else {
        format!("{month} {d}, {y}")
    }
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

#[allow(dead_code)]
pub fn get_issue_html_badge(issue: &GitHubIssue) -> &'static str {
    if issue.state == "closed" {
        if matches!(
            issue.state_reason.as_deref(),
            Some("not_planned") | Some("duplicate")
        ) {
            "not_planned"
        } else {
            "closed"
        }
    } else {
        "open"
    }
}

fn strip_scripts(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    while let Some(rel_start) = lower[cursor..].find("<script") {
        let start = cursor + rel_start;
        out.push_str(&html[cursor..start]);
        if let Some(rel_end) = lower[start..].find("</script>") {
            cursor = start + rel_end + "</script>".len();
        } else {
            cursor = html.len();
            break;
        }
    }
    out.push_str(&html[cursor..]);
    out
}

fn expand_markdown_images(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("![") {
        out.push_str(&rest[..pos]);
        let after_bang = &rest[pos + 2..];
        if let Some(close_bracket) = after_bang.find("](") {
            let alt = &after_bang[..close_bracket];
            let after_paren = &after_bang[close_bracket + 2..];
            if let Some(close_paren) = after_paren.find(')') {
                let src = &after_paren[..close_paren];
                if (src.starts_with("http://") || src.starts_with("https://"))
                    && !src.chars().any(char::is_whitespace)
                {
                    out.push_str("\n\n<img alt=\"");
                    out.push_str(&escape_html(alt));
                    out.push_str("\" src=\"");
                    out.push_str(&escape_html(src));
                    out.push_str("\">\n\n");
                    rest = &after_paren[close_paren + 1..];
                    continue;
                }
            }
        }
        out.push_str("![");
        rest = after_bang;
    }
    out.push_str(rest);
    out
}

fn looks_like_html_tag(s: &str) -> bool {
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'<' && bytes[i + 1].is_ascii_alphabetic() {
            if bytes[i + 2..].iter().any(|&b| b == b'>') {
                return true;
            }
        }
    }
    false
}

pub fn to_issue_body_html(body: Option<&str>, empty_body: &str) -> String {
    let text = body
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(empty_body);
    let with_images = expand_markdown_images(text);
    if looks_like_html_tag(&with_images) {
        let mut blocks = String::new();
        for block in with_images.split("\n\n") {
            let trimmed = block.trim();
            if trimmed.is_empty() {
                continue;
            }
            if looks_like_html_tag(trimmed) {
                blocks.push_str(&trimmed.replace('\n', "<br>"));
            } else {
                blocks.push_str("<p>");
                blocks.push_str(&escape_html(trimmed).replace('\n', "<br>"));
                blocks.push_str("</p>");
            }
        }
        return strip_scripts(&blocks);
    }

    let paragraphs: Vec<String> = with_images
        .split("\n\n")
        .map(|p| escape_html(p).replace('\n', "<br>"))
        .collect();
    format!("<p>{}</p>", paragraphs.join("</p><p>"))
}

pub fn get_sized_avatar_url(avatar_url: &str, size: i32) -> String {
    let sep = if avatar_url.contains('?') { '&' } else { '?' };
    format!("{avatar_url}{sep}s={size}")
}

#[allow(dead_code)]
pub struct IssueCommentHtmlInput<'a> {
    pub author: &'a str,
    pub avatar_url: Option<&'a str>,
    pub created_text: &'a str,
    pub body: Option<&'a str>,
}

#[allow(dead_code)]
fn apply_template(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in pairs {
        let token = format!("{{{{{k}}}}}");
        out = out.replace(&token, v);
    }
    out
}

#[allow(dead_code)]
fn render_issue_comment_html(comment: &IssueCommentHtmlInput<'_>, empty_body: &str) -> String {
    let avatar = match comment.avatar_url.filter(|u| !u.is_empty()) {
        Some(url) => format!(
            r#"<img class="gh-avatar" src="{}" alt="">"#,
            escape_html(&get_sized_avatar_url(url, 40))
        ),
        None => String::new(),
    };
    let author = escape_html(comment.author);
    let created = escape_html(comment.created_text);
    let body = to_issue_body_html(comment.body, empty_body);
    apply_template(
        COMMENT_TEMPLATE,
        &[
            ("avatar", &avatar),
            ("author", &author),
            ("createdText", &created),
            ("body", &body),
        ],
    )
}

#[allow(dead_code)]
pub fn format_github_issue_html(
    issue: &GitHubIssue,
    repository: &str,
    state_text: &str,
    author: &str,
    opened_text: &str,
    empty_body: &str,
    comments: &[IssueCommentHtmlInput<'_>],
) -> String {
    let labels_html: String = issue
        .labels
        .iter()
        .filter(|l| !l.name.is_empty())
        .map(|l: &GitHubLabel| {
            let valid_hex = (3..=8).contains(&l.color.len())
                && l.color.bytes().all(|b| b.is_ascii_hexdigit());
            let style = if valid_hex {
                format!(" style=\"border-color:#{0};color:#{0}\"", l.color)
            } else {
                String::new()
            };
            format!("<span class=\"gh-label\"{style}>{}</span>", escape_html(&l.name))
        })
        .collect();
    let labels_block = if labels_html.is_empty() {
        String::new()
    } else {
        format!("<div class=\"gh-labels\">{labels_html}</div>")
    };

    let mut thread = String::new();
    thread.push_str(&render_issue_comment_html(
        &IssueCommentHtmlInput {
            author,
            avatar_url: issue.user.as_ref().map(|u| u.avatar_url.as_str()),
            created_text: opened_text,
            body: issue.body.as_deref(),
        },
        empty_body,
    ));
    for c in comments {
        thread.push_str(&render_issue_comment_html(c, empty_body));
    }

    let title = escape_html(&issue.title);
    let number = issue.number.to_string();
    let badge = get_issue_html_badge(issue);
    let state = escape_html(state_text);
    let author_esc = escape_html(author);
    let opened_esc = escape_html(opened_text);
    let repo_esc = escape_html(repository);

    apply_template(
        DETAIL_TEMPLATE,
        &[
            ("title", &title),
            ("number", &number),
            ("badge", badge),
            ("stateText", &state),
            ("author", &author_esc),
            ("openedText", &opened_esc),
            ("repository", &repo_esc),
            ("labels", &labels_block),
            ("thread", &thread),
        ],
    )
}

pub fn build_notification_url(n: &GitHubNotification) -> String {
    if n.subject.subject_type == "RepositoryInvitation" {
        return format!("{}/invitations", n.repository.html_url);
    }
    let Some(raw) = n.subject.url.as_deref().filter(|s| !s.is_empty()) else {
        if n.subject.subject_type == "CheckSuite" {
            return format!("{}/actions", n.repository.html_url);
        }
        return n.repository.html_url.clone();
    };
    let mut url = raw
        .replace("https://api.github.com/repos", "https://github.com")
        .replace("/pulls/", "/pull/");
    if url.contains("/releases/") {
        url = url.replace("/repos/", "/");
        if let Some(pos) = url.rfind('/') {
            url.truncate(pos);
        }
    }
    if let Some(latest) = n.subject.latest_comment_url.as_deref() {
        if let Some(pos) = latest.rfind("comments/") {
            let digits = &latest[pos + "comments/".len()..];
            let num: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !num.is_empty() {
                url = format!("{url}#issuecomment-{num}");
            }
        }
    }
    url
}

pub fn get_notification_type_title(subject_type: &str) -> &str {
    match subject_type {
        "PullRequest" => "Pull Request",
        "CheckSuite" => "Check Suite",
        "RepositoryInvitation" => "Repository Invitation",
        "RepositoryVulnerabilityAlert" => "Repository Vulnerability Alert",
        other => other,
    }
}

pub fn get_notification_type_translation_key(subject_type: &str) -> &'static str {
    match subject_type {
        "PullRequest" => "notification_type_pull_request",
        "CheckSuite" => "notification_type_check_suite",
        "RepositoryInvitation" => "notification_type_repository_invitation",
        "RepositoryVulnerabilityAlert" => "notification_type_repository_vulnerability_alert",
        "Issue" => "notification_type_issue",
        "Release" => "notification_type_release",
        _ => "notification_type_default",
    }
}

pub fn get_notification_reason_label(reason: &str) -> &'static str {
    match reason {
        "assign" => "Assigned",
        "author" => "Author",
        "comment" => "Commented",
        "ci_activity" => "CI Activity",
        "invitation" => "Invited",
        "manual" => "Subscribed",
        "mention" => "Mentioned",
        "review_requested" => "Review Requested",
        "security_alert" => "Security Alert",
        "state_change" => "Changed",
        "subscribed" => "Watching",
        "team_mention" => "Team Mentioned",
        _ => "",
    }
}

pub fn get_notification_reason_translation_key(reason: &str) -> &'static str {
    match reason {
        "assign" => "notification_reason_assign",
        "author" => "notification_reason_author",
        "comment" => "notification_reason_comment",
        "ci_activity" => "notification_reason_ci_activity",
        "invitation" => "notification_reason_invitation",
        "manual" => "notification_reason_manual",
        "mention" => "notification_reason_mention",
        "review_requested" => "notification_reason_review_requested",
        "security_alert" => "notification_reason_security_alert",
        "state_change" => "notification_reason_state_change",
        "subscribed" => "notification_reason_subscribed",
        "team_mention" => "notification_reason_team_mention",
        _ => "notification_reason_unknown",
    }
}

pub fn get_notification_subject_state_from_api_data(
    subject_type: &str,
    data: &serde_json::Value,
) -> Option<String> {
    if subject_type == "PullRequest"
        && (data.get("merged").and_then(|v| v.as_bool()) == Some(true)
            || data
                .get("merged_at")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false))
    {
        return Some("merged".to_string());
    }
    let state = data
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if state == "open" {
        return Some("open".to_string());
    }
    if state == "closed" {
        let reason = data
            .get("state_reason")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if reason == "not_planned" || reason == "duplicate" {
            return Some("not_planned".to_string());
        }
        return Some("closed".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GitHubNotificationRepo, GitHubNotificationSubject};

    #[test]
    fn formats_rfc3339_dates_and_compact_ages() {
        let now = parse_rfc3339_ms("2026-12-05T12:00:00Z").unwrap();
        assert_eq!(
            format_compact_issue_date("2026-12-05T11:59:30Z", now),
            "now"
        );
        assert_eq!(
            format_compact_issue_date("2026-12-05T11:45:00Z", now),
            "15m"
        );
        assert_eq!(
            format_compact_issue_date("2026-12-05T09:00:00Z", now),
            "3h"
        );
        assert_eq!(
            format_compact_issue_date("2026-12-04T10:00:00Z", now),
            "1d"
        );
        assert_eq!(
            format_compact_issue_date("2026-10-02T10:00:00Z", now),
            "Oct 2"
        );
        assert_eq!(
            format_compact_issue_date("2025-10-02T10:00:00Z", now),
            "Oct 2, 2025"
        );
        assert_eq!(format_date_days_ago(1, now), "2026-12-04");
    }

    #[test]
    fn builds_notification_url_and_strips_scripts() {
        let n = GitHubNotification {
            id: "1".into(),
            subject: GitHubNotificationSubject {
                subject_type: "PullRequest".into(),
                title: "PR".into(),
                url: Some("https://api.github.com/repos/owner/repo/pulls/12".into()),
                latest_comment_url: Some(
                    "https://api.github.com/repos/owner/repo/issues/comments/99".into(),
                ),
            },
            repository: GitHubNotificationRepo {
                full_name: "owner/repo".into(),
                html_url: "https://github.com/owner/repo".into(),
            },
            ..Default::default()
        };
        assert_eq!(
            build_notification_url(&n),
            "https://github.com/owner/repo/pull/12#issuecomment-99"
        );
        let html = to_issue_body_html(Some("hello <script>alert(1)</script> world"), "empty");
        assert!(!html.contains("script"));
        assert!(html.contains("hello"));
    }
}
