use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wox_plugin::{
    Context, RefreshQueryParam, ShowToastMsgOption, UpdatableResult, WoxApi, WoxPreview,
    WoxPreviewTag, WoxViewPreviewEvent,
};

use crate::format::{format_compact_issue_date, format_readable_utc, get_sized_avatar_url, now_ms};
use crate::github::{
    close_issue, create_issue_comment, fetch_cached_images, get_issue_assignee_logins,
};
use crate::types::{GitHubIssue, GitHubIssueComment, PluginSettings};

#[derive(Clone)]
pub struct IssueViewStrings {
    pub unknown_author: String,
    pub no_description: String,
    pub opened_ago_template: String,
    pub commented_ago_template: String,
    pub state_open: String,
    pub state_closed: String,
    pub state_closed_completed: String,
    pub state_closed_not_planned: String,
    pub preview_state: String,
    pub preview_repository: String,
    pub preview_comments: String,
    pub preview_updated: String,
    pub preview_updated_template: String,
    pub preview_author: String,
    pub preview_assignees: String,
    pub preview_assigned_template: String,
    pub preview_labels: String,
    pub comment_single: String,
    pub comments_plural_template: String,
    pub reply_tab_write: String,
    pub reply_tab_preview: String,
    pub reply_preview_empty: String,
    pub reply_placeholder: String,
    pub reply_hint: String,
    pub reply_mention_label: String,
    pub reply_submit_button: String,
    pub reply_close_button: String,
    pub reply_close_with_comment_button: String,
    pub reply_submitting_button: String,
    pub notify_reply_empty: String,
    pub notify_replied_template: String,
    pub notify_replied_and_closed_template: String,
    pub notify_closed_template: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodySegment {
    Markdown(String),
    Image {
        url: String,
        alt: String,
        width: Option<u32>,
        height: Option<u32>,
    },
}

fn format_template(template: &str, arg: &str) -> String {
    if let Some(pos) = template.find("%s") {
        let mut out = template.to_string();
        out.replace_range(pos..pos + 2, arg);
        out
    } else {
        template.to_string()
    }
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let attr_bytes = attr_name.as_bytes();
    let mut i = 0usize;
    while i + attr_bytes.len() < bytes.len() {
        if &bytes[i..i + attr_bytes.len()] == attr_bytes {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                let mut j = i + attr_bytes.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let quote = bytes[j];
                        let start = j + 1;
                        if let Some(rel_end) = tag[start..].find(quote as char) {
                            return Some(tag[start..start + rel_end].trim().to_string());
                        }
                    } else {
                        let start = j;
                        let mut end = start;
                        while end < bytes.len()
                            && !bytes[end].is_ascii_whitespace()
                            && bytes[end] != b'>'
                            && bytes[end] != b'/'
                        {
                            end += 1;
                        }
                        if end > start {
                            return Some(tag[start..end].to_string());
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn find_next_html_img(text: &str) -> Option<(usize, usize, BodySegment)> {
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("<img") {
        let start = search_from + rel;
        let after = lower.as_bytes().get(start + 4).copied();
        if !matches!(after, Some(b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            search_from = start + 4;
            continue;
        }
        let Some(rel_end) = text[start..].find('>') else {
            return None;
        };
        let end = start + rel_end + 1;
        let tag = &text[start..end];
        if let Some(src) = extract_html_attr(tag, "src") {
            if src.starts_with("http://") || src.starts_with("https://") {
                let alt = extract_html_attr(tag, "alt").unwrap_or_default();
                let width = extract_html_attr(tag, "width").and_then(|v| v.parse::<u32>().ok());
                let height = extract_html_attr(tag, "height").and_then(|v| v.parse::<u32>().ok());
                return Some((
                    start,
                    end,
                    BodySegment::Image {
                        url: src,
                        alt,
                        width,
                        height,
                    },
                ));
            }
        }
        search_from = end;
    }
    None
}

fn find_next_md_img(text: &str) -> Option<(usize, usize, BodySegment)> {
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find("![") {
        let start = search_from + rel;
        let after_bang = &text[start + 2..];
        let Some(close_bracket) = after_bang.find("](") else {
            search_from = start + 2;
            continue;
        };
        let alt = &after_bang[..close_bracket];
        let after_paren = &after_bang[close_bracket + 2..];
        let Some(close_paren) = after_paren.find(')') else {
            search_from = start + 2;
            continue;
        };
        let url = after_paren[..close_paren].trim();
        let end = start + 2 + close_bracket + 2 + close_paren + 1;
        if (url.starts_with("http://") || url.starts_with("https://"))
            && !url.chars().any(char::is_whitespace)
        {
            return Some((
                start,
                end,
                BodySegment::Image {
                    url: url.to_string(),
                    alt: alt.trim().to_string(),
                    width: None,
                    height: None,
                },
            ));
        }
        search_from = start + 2;
    }
    None
}

pub fn parse_body_segments(body: &str) -> Vec<BodySegment> {
    let mut segments = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let html_hit = find_next_html_img(rest);
        let md_hit = find_next_md_img(rest);
        let next = match (html_hit, md_hit) {
            (Some(h), Some(m)) => {
                if h.0 <= m.0 {
                    Some(h)
                } else {
                    Some(m)
                }
            }
            (Some(h), None) => Some(h),
            (None, Some(m)) => Some(m),
            (None, None) => None,
        };
        let Some((start, end, img)) = next else {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                segments.push(BodySegment::Markdown(trimmed.to_string()));
            }
            break;
        };
        let before = rest[..start].trim();
        if !before.is_empty() {
            segments.push(BodySegment::Markdown(before.to_string()));
        }
        segments.push(img);
        rest = &rest[end..];
    }
    segments
}

pub fn fit_body_image_dimensions(width: Option<u32>, height: Option<u32>) -> (u32, u32) {
    const MAX_W: f64 = 640.0;
    const MAX_H: f64 = 360.0;
    if let (Some(w), Some(h)) = (width, height) {
        if w > 0 && h > 0 {
            let scale = (MAX_W / w as f64).min(MAX_H / h as f64).min(1.0);
            let out_w = ((w as f64 * scale).round() as u32).clamp(48, 640);
            let out_h = ((h as f64 * scale).round() as u32).clamp(48, 360);
            return (out_w, out_h);
        }
    }
    (580, 320)
}

pub fn collect_issue_image_urls(
    issue: &GitHubIssue,
    comments: &[GitHubIssueComment],
    viewer_avatar_url: Option<&str>,
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut push_url = |url: String| {
        if !url.is_empty() && seen.insert(url.clone()) {
            urls.push(url);
        }
    };

    if let Some(u) = issue.user.as_ref() {
        if !u.avatar_url.trim().is_empty() {
            push_url(get_sized_avatar_url(&u.avatar_url, 40));
        }
    }
    for c in comments {
        if let Some(u) = c.user.as_ref() {
            if !u.avatar_url.trim().is_empty() {
                push_url(get_sized_avatar_url(&u.avatar_url, 40));
            }
        }
    }
    if let Some(v_url) = viewer_avatar_url {
        if !v_url.trim().is_empty() {
            push_url(get_sized_avatar_url(v_url, 40));
        }
    }

    if let Some(body) = issue.body.as_deref() {
        for seg in parse_body_segments(body) {
            if let BodySegment::Image { url, .. } = seg {
                push_url(url);
            }
        }
    }
    for c in comments {
        if let Some(body) = c.body.as_deref() {
            for seg in parse_body_segments(body) {
                if let BodySegment::Image { url, .. } = seg {
                    push_url(url);
                }
            }
        }
    }

    urls
}

pub fn collect_issue_mention_candidates(
    issue: &GitHubIssue,
    comments: &[GitHubIssueComment],
    viewer_login: &str,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let viewer_lower = viewer_login.trim().to_ascii_lowercase();

    let mut push_login = |login: &str, skip_viewer: bool| {
        let trimmed = login.trim();
        if trimmed.is_empty() {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if skip_viewer && !viewer_lower.is_empty() && lower == viewer_lower {
            return;
        }
        if seen.insert(lower) {
            out.push(trimmed.to_string());
        }
    };

    for comment in comments.iter().rev() {
        if let Some(user) = comment.user.as_ref() {
            push_login(&user.login, true);
        }
    }
    if let Some(author) = issue.user.as_ref() {
        push_login(&author.login, true);
    }
    for assignee in &issue.assignees {
        push_login(&assignee.login, true);
    }
    if !viewer_login.trim().is_empty() {
        push_login(viewer_login, false);
    }
    out
}

pub fn active_mention_query(text: &str) -> Option<(usize, &str)> {
    let at_idx = text.rfind('@')?;
    if at_idx > 0 {
        let prev = text[..at_idx].chars().next_back()?;
        if !prev.is_whitespace()
            && !matches!(prev, '(' | '[' | ',' | ':' | '：' | '，' | '（')
        {
            return None;
        }
    }
    let prefix = &text[at_idx + 1..];
    if prefix.len() > 39
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some((at_idx, prefix))
}

pub fn filter_mention_candidates<'a>(candidates: &'a [String], prefix: &str) -> Vec<&'a str> {
    if prefix.is_empty() {
        return candidates.iter().take(6).map(String::as_str).collect();
    }
    let lower = prefix.to_ascii_lowercase();
    let mut starts = Vec::new();
    let mut contains = Vec::new();
    for candidate in candidates {
        let cand_lower = candidate.to_ascii_lowercase();
        if cand_lower.starts_with(&lower) {
            starts.push(candidate.as_str());
        } else if cand_lower.contains(&lower) {
            contains.push(candidate.as_str());
        }
    }
    starts.into_iter().chain(contains).take(6).collect()
}

pub fn apply_mention_to_draft(draft: &str, login: &str) -> String {
    if let Some((at_idx, _)) = active_mention_query(draft) {
        let mut out = String::with_capacity(at_idx + login.len() + 2);
        out.push_str(&draft[..at_idx]);
        out.push('@');
        out.push_str(login);
        out.push(' ');
        return out;
    }
    let mut out = draft.to_string();
    if !out.is_empty() && !out.chars().last().is_some_and(char::is_whitespace) {
        out.push(' ');
    }
    out.push('@');
    out.push_str(login);
    out.push(' ');
    out
}

fn issue_state_label(issue: &GitHubIssue, strings: &IssueViewStrings) -> String {
    if issue.state.eq_ignore_ascii_case("closed") {
        if issue.state_reason.as_deref() == Some("not_planned") {
            return strings.state_closed_not_planned.clone();
        }
        if issue.state_reason.as_deref() == Some("completed") {
            return strings.state_closed_completed.clone();
        }
        return strings.state_closed.clone();
    }
    strings.state_open.clone()
}

fn issue_badge_color(issue: &GitHubIssue) -> &'static str {
    if issue.state.eq_ignore_ascii_case("closed") {
        if matches!(
            issue.state_reason.as_deref(),
            Some("not_planned") | Some("duplicate")
        ) {
            "#6e7681"
        } else {
            "#8957e5"
        }
    } else {
        "#238636"
    }
}

pub fn build_issue_preview_tags(
    issue: &GitHubIssue,
    repo_full_name: &str,
    strings: &IssueViewStrings,
    now: i64,
) -> Vec<WoxPreviewTag> {
    let state_text = issue_state_label(issue, strings);
    let author_login = issue
        .user
        .as_ref()
        .map(|u| u.login.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(strings.unknown_author.as_str());
    let assignees = get_issue_assignee_logins(issue);
    let label_names: Vec<&str> = issue
        .labels
        .iter()
        .map(|l| l.name.as_str())
        .filter(|n| !n.trim().is_empty())
        .collect();

    let mut tags = vec![
        WoxPreviewTag {
            label: state_text,
            tooltip: strings.preview_state.clone(),
        },
        WoxPreviewTag {
            label: format!("{repo_full_name}#{}", issue.number),
            tooltip: strings.preview_repository.clone(),
        },
    ];

    if issue.comments > 0 {
        let comment_label = if issue.comments == 1 {
            strings.comment_single.clone()
        } else {
            format_template(
                &strings.comments_plural_template,
                &issue.comments.to_string(),
            )
        };
        tags.push(WoxPreviewTag {
            label: comment_label,
            tooltip: strings.preview_comments.clone(),
        });
    }

    let updated_compact = format_compact_issue_date(&issue.updated_at, now);
    let updated_readable = format_readable_utc(&issue.updated_at);
    let updated_display = if updated_compact.is_empty() {
        updated_readable.as_str()
    } else {
        updated_compact.as_str()
    };
    tags.push(WoxPreviewTag {
        label: format_template(&strings.preview_updated_template, updated_display),
        tooltip: format!("{}: {} UTC", strings.preview_updated, updated_readable),
    });

    tags.push(WoxPreviewTag {
        label: format!("@{author_login}"),
        tooltip: strings.preview_author.clone(),
    });

    if !assignees.is_empty() {
        let assignees_text = assignees
            .iter()
            .map(|l| format!("@{l}"))
            .collect::<Vec<_>>()
            .join(", ");
        tags.push(WoxPreviewTag {
            label: format_template(&strings.preview_assigned_template, &assignees_text),
            tooltip: strings.preview_assignees.clone(),
        });
    }

    if !label_names.is_empty() {
        tags.push(WoxPreviewTag {
            label: label_names.join(", "),
            tooltip: strings.preview_labels.clone(),
        });
    }

    tags
}

struct IssueViewState {
    settings: PluginSettings,
    owner: String,
    repo: String,
    repo_full_name: String,
    viewer_login: String,
    viewer_avatar_url: Option<String>,
    issue: GitHubIssue,
    comments: Vec<GitHubIssueComment>,
    strings: IssueViewStrings,
    image_map: HashMap<String, String>,
    draft: String,
    revision: u64,
    active_tab: String,
    show_mentions: bool,
    dismissed_mention_at: Option<usize>,
    mention_selected_index: usize,
    submitting: bool,
    error: String,
}

fn render_body_nodes(content: &str, image_map: &HashMap<String, String>) -> Vec<Value> {
    let segments = parse_body_segments(content);
    if segments.is_empty() {
        return vec![json!({
            "type": "markdown",
            "props": { "content": content }
        })];
    }
    let mut nodes = Vec::with_capacity(segments.len());
    for seg in segments {
        match seg {
            BodySegment::Markdown(md) => {
                nodes.push(json!({
                    "type": "markdown",
                    "props": { "content": md }
                }));
            }
            BodySegment::Image {
                url,
                alt,
                width,
                height,
            } => {
                if let Some(path) = image_map.get(&url) {
                    let (w, h) = fit_body_image_dimensions(width, height);
                    nodes.push(json!({
                        "type": "image",
                        "props": {
                            "source": {
                                "imageType": "absolute",
                                "imageData": path
                            },
                            "fit": "contain",
                            "style": {
                                "alignSelf": "start",
                                "width": w,
                                "height": h
                            }
                        }
                    }));
                } else {
                    let label = if alt.trim().is_empty() {
                        "[Image]".to_string()
                    } else {
                        alt
                    };
                    nodes.push(json!({
                        "type": "link",
                        "props": {
                            "url": url,
                            "label": label
                        }
                    }));
                }
            }
        }
    }
    nodes
}

fn avatar_node(avatar_url: Option<&str>, image_map: &HashMap<String, String>) -> Option<Value> {
    let raw = avatar_url?.trim();
    if raw.is_empty() {
        return None;
    }
    let sized = get_sized_avatar_url(raw, 40);
    let path = image_map.get(&sized).or_else(|| image_map.get(raw))?;
    Some(json!({
        "type": "image",
        "props": {
            "source": {
                "imageType": "absolute",
                "imageData": path
            },
            "fit": "cover",
            "style": {
                "width": 20,
                "height": 20,
                "borderRadius": 10
            }
        }
    }))
}

fn build_comment_card(
    key: String,
    author: &str,
    avatar_url: Option<&str>,
    created_at: &str,
    created_template: &str,
    body: Option<&str>,
    no_description: &str,
    image_map: &HashMap<String, String>,
    now: i64,
) -> Value {
    let compact = format_compact_issue_date(created_at, now);
    let created_display = if compact.is_empty() {
        created_at
    } else {
        compact.as_str()
    };
    let created_text = format_template(created_template, created_display);
    let content = body
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(no_description);

    let mut header_children = Vec::new();
    if let Some(img) = avatar_node(avatar_url, image_map) {
        header_children.push(img);
    }
    header_children.push(json!({
        "type": "text",
        "props": {
            "text": format!("@{author}"),
            "style": {
                "fontSize": 13,
                "fontWeight": "semibold",
                "color": "$text"
            }
        }
    }));
    header_children.push(json!({
        "type": "text",
        "props": {
            "text": created_text,
            "style": {
                "fontSize": 12,
                "color": "$textSecondary"
            }
        }
    }));

    json!({
        "type": "column",
        "key": key,
        "props": {
            "style": {
                "borderColor": "$border",
                "borderWidth": 1,
                "borderRadius": 8,
                "backgroundColor": "$surface",
                "alignItems": "stretch"
            }
        },
        "children": [
            {
                "type": "row",
                "props": {
                    "style": {
                        "padding": { "horizontal": 12, "vertical": 8 },
                        "gap": 8,
                        "alignItems": "center",
                        "borderColor": "$border",
                        "borderBottomWidth": 1
                    }
                },
                "children": header_children
            },
            {
                "type": "column",
                "props": {
                    "style": {
                        "padding": 12,
                        "gap": 10,
                        "alignItems": "stretch"
                    }
                },
                "children": render_body_nodes(content, image_map)
            }
        ]
    })
}

fn collect_author_avatars(
    issue: &GitHubIssue,
    comments: &[GitHubIssueComment],
    viewer_login: &str,
    viewer_avatar_url: Option<&str>,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(u) = issue.user.as_ref() {
        if !u.login.is_empty() && !u.avatar_url.is_empty() {
            map.insert(u.login.to_ascii_lowercase(), u.avatar_url.clone());
        }
    }
    for c in comments {
        if let Some(u) = c.user.as_ref() {
            if !u.login.is_empty() && !u.avatar_url.is_empty() {
                map.insert(u.login.to_ascii_lowercase(), u.avatar_url.clone());
            }
        }
    }
    if !viewer_login.trim().is_empty() {
        if let Some(url) = viewer_avatar_url.filter(|u| !u.trim().is_empty()) {
            map.insert(viewer_login.to_ascii_lowercase(), url.to_string());
        }
    }
    map
}

fn visible_mention_suggestions<'a>(
    candidates: &'a [String],
    draft: &str,
    show_mentions: bool,
    dismissed_mention_at: Option<usize>,
) -> Vec<&'a str> {
    let active = active_mention_query(draft);
    let active_visible = active.filter(|(idx, _)| dismissed_mention_at != Some(*idx));
    if active_visible.is_none() && !show_mentions {
        return Vec::new();
    }
    let prefix = active_visible.map(|(_, p)| p).unwrap_or("");
    filter_mention_candidates(candidates, prefix)
}

fn mention_suggestions_for_state(state: &IssueViewState) -> (Vec<String>, Vec<String>) {
    let candidates =
        collect_issue_mention_candidates(&state.issue, &state.comments, &state.viewer_login);
    let filtered = visible_mention_suggestions(
        &candidates,
        &state.draft,
        state.show_mentions,
        state.dismissed_mention_at,
    )
    .into_iter()
    .map(ToString::to_string)
    .collect();
    (candidates, filtered)
}

fn build_tab_pill(key: &str, label: &str, active: bool, disabled: bool, handler: &str) -> Value {
    let mut style = if active {
        json!({
            "backgroundColor": "$hover",
            "borderColor": "$border",
            "borderWidth": 1,
            "borderRadius": 6,
            "padding": { "horizontal": 10, "vertical": 4 },
            "alignItems": "center"
        })
    } else {
        json!({
            "borderRadius": 6,
            "padding": { "horizontal": 10, "vertical": 4 },
            "alignItems": "center"
        })
    };
    if disabled {
        style["opacity"] = json!(0.55);
    }

    let mut props = json!({
        "label": label,
        "style": style
    });
    if !disabled {
        props["onPress"] = json!({ "$handler": handler });
        if !active {
            props["hoverStyle"] = json!({ "backgroundColor": "$hover" });
        }
    }

    json!({
        "type": "row",
        "key": key,
        "props": props,
        "children": [
            {
                "type": "text",
                "props": {
                    "text": label,
                    "style": {
                        "fontSize": 12,
                        "fontWeight": if active { "semibold" } else { "regular" },
                        "color": if active { "$text" } else { "$textSecondary" }
                    }
                }
            }
        ]
    })
}

fn build_action_pill(
    key: &str,
    label: &str,
    disabled: bool,
    handler: &str,
    base_bg: Value,
    base_border: Value,
    text_color: Value,
    hover_bg: Value,
    hover_border: Value,
    pressed_bg: Value,
    pressed_border: Value,
) -> Value {
    let mut style = json!({
        "backgroundColor": base_bg,
        "borderColor": base_border,
        "borderWidth": 1,
        "borderRadius": 6,
        "padding": { "horizontal": 14, "vertical": 7 },
        "alignItems": "center"
    });
    if disabled {
        style["opacity"] = json!(0.55);
    }

    let mut props = json!({
        "label": label,
        "style": style
    });
    if !disabled {
        props["onPress"] = json!({ "$handler": handler });
        props["hoverStyle"] = json!({
            "backgroundColor": hover_bg,
            "borderColor": hover_border
        });
        props["pressedStyle"] = json!({
            "backgroundColor": pressed_bg,
            "borderColor": pressed_border
        });
    }

    json!({
        "type": "row",
        "key": key,
        "props": props,
        "children": [
            {
                "type": "text",
                "props": {
                    "text": label,
                    "style": {
                        "fontSize": 13,
                        "fontWeight": "semibold",
                        "color": text_color
                    }
                }
            }
        ]
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_issue_woxview_json(
    issue: &GitHubIssue,
    repo_full_name: &str,
    comments: &[GitHubIssueComment],
    strings: &IssueViewStrings,
    image_map: &HashMap<String, String>,
    now: i64,
    include_reply_box: bool,
    viewer_login: &str,
    viewer_avatar_url: Option<&str>,
    draft: &str,
    revision: u64,
    active_tab: &str,
    show_mentions: bool,
    dismissed_mention_at: Option<usize>,
    mention_selected_index: usize,
    submitting: bool,
    error: &str,
) -> String {
    let author_login = issue
        .user
        .as_ref()
        .map(|u| u.login.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(strings.unknown_author.as_str());
    let state_text = issue_state_label(issue, strings);
    let badge_color = issue_badge_color(issue);
    let opened_compact = format_compact_issue_date(&issue.created_at, now);
    let opened_display = if opened_compact.is_empty() {
        issue.created_at.as_str()
    } else {
        opened_compact.as_str()
    };
    let opened_text = format_template(&strings.opened_ago_template, opened_display);

    let mut header_children = vec![
        json!({
            "type": "text",
            "key": "issue-title",
            "props": {
                "selectable": true,
                "style": {
                    "fontSize": 20,
                    "fontWeight": "bold",
                    "color": "$text"
                }
            },
            "children": [
                {
                    "type": "span",
                    "props": { "text": issue.title }
                },
                {
                    "type": "span",
                    "props": {
                        "text": format!(" #{}", issue.number),
                        "style": { "color": "$textSecondary" }
                    }
                }
            ]
        }),
        json!({
            "type": "row",
            "key": "issue-meta",
            "props": {
                "wrap": true,
                "style": {
                    "gap": 8,
                    "alignItems": "center"
                }
            },
            "children": [
                {
                    "type": "row",
                    "key": "issue-state-pill",
                    "props": {
                        "style": {
                            "backgroundColor": badge_color,
                            "borderRadius": 999,
                            "padding": { "horizontal": 10, "vertical": 3 },
                            "alignItems": "center"
                        }
                    },
                    "children": [
                        {
                            "type": "text",
                            "props": {
                                "text": state_text,
                                "style": {
                                    "color": "#ffffff",
                                    "fontSize": 12,
                                    "fontWeight": "semibold"
                                }
                            }
                        }
                    ]
                },
                {
                    "type": "text",
                    "props": {
                        "text": format!("@{author_login} {opened_text} · {repo_full_name}"),
                        "style": {
                            "fontSize": 12,
                            "color": "$textSecondary"
                        }
                    }
                }
            ]
        }),
    ];

    let label_nodes: Vec<Value> = issue
        .labels
        .iter()
        .filter(|l| !l.name.trim().is_empty())
        .map(|l| {
            let valid_hex = matches!(l.color.len(), 3 | 6 | 8)
                && l.color.bytes().all(|b| b.is_ascii_hexdigit());
            if valid_hex {
                json!({
                    "type": "tag",
                    "props": {
                        "text": l.name,
                        "style": { "color": format!("#{}", l.color) }
                    }
                })
            } else {
                json!({
                    "type": "tag",
                    "props": { "text": l.name }
                })
            }
        })
        .collect();
    if !label_nodes.is_empty() {
        header_children.push(json!({
            "type": "row",
            "key": "issue-labels",
            "props": {
                "wrap": true,
                "style": { "gap": 6 }
            },
            "children": label_nodes
        }));
    }

    let mut root_children = vec![
        json!({
            "type": "column",
            "key": "issue-header",
            "props": {
                "style": { "gap": 8, "alignItems": "stretch" }
            },
            "children": header_children
        }),
        build_comment_card(
            "issue-body-card".to_string(),
            author_login,
            issue.user.as_ref().map(|u| u.avatar_url.as_str()),
            &issue.created_at,
            &strings.opened_ago_template,
            issue.body.as_deref(),
            &strings.no_description,
            image_map,
            now,
        ),
    ];

    for c in comments {
        let c_author = c
            .user
            .as_ref()
            .map(|u| u.login.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(strings.unknown_author.as_str());
        root_children.push(build_comment_card(
            format!("comment-{}", c.id),
            c_author,
            c.user.as_ref().map(|u| u.avatar_url.as_str()),
            &c.created_at,
            &strings.commented_ago_template,
            c.body.as_deref(),
            &strings.no_description,
            image_map,
            now,
        ));
    }

    let mut popup_node: Option<Value> = None;

    if include_reply_box {
        let candidates = collect_issue_mention_candidates(issue, comments, viewer_login);
        let filtered_mentions = visible_mention_suggestions(
            &candidates,
            draft,
            show_mentions,
            dismissed_mention_at,
        );

        let is_preview_tab = active_tab == "preview";

        let tab_buttons = vec![
            build_tab_pill(
                "tab-write",
                &strings.reply_tab_write,
                !is_preview_tab,
                submitting,
                "tab_write",
            ),
            build_tab_pill(
                "tab-preview",
                &strings.reply_tab_preview,
                is_preview_tab,
                submitting,
                "tab_preview",
            ),
        ];

        let mut editor_header_children = vec![json!({
            "type": "row",
            "props": {
                "style": { "gap": 4, "alignItems": "center" }
            },
            "children": tab_buttons
        })];
        if !candidates.is_empty() && !is_preview_tab {
            editor_header_children.push(build_tab_pill(
                "mention-toggle",
                "@",
                show_mentions,
                submitting,
                "toggle_mentions",
            ));
        }

        let editor_body = if is_preview_tab {
            let preview_children = if draft.trim().is_empty() {
                vec![json!({
                    "type": "text",
                    "props": {
                        "text": strings.reply_preview_empty,
                        "style": { "color": "$textSecondary", "fontSize": 13 }
                    }
                })]
            } else {
                render_body_nodes(draft, image_map)
            };
            json!({
                "type": "column",
                "key": "reply-preview-body",
                "props": {
                    "style": {
                        "padding": 12,
                        "gap": 8,
                        "minHeight": 112,
                        "alignItems": "stretch"
                    }
                },
                "children": preview_children
            })
        } else {
            let mut input_props = json!({
                "name": "body",
                "value": draft,
                "revision": revision,
                "maxLines": 5,
                "placeholder": strings.reply_placeholder,
                "changeDebounce": 0,
                "onChange": { "$handler": "draft_changed" }
            });
            if !error.trim().is_empty() {
                input_props["error"] = json!(error);
            }
            json!({
                "type": "view",
                "props": {
                    "style": { "padding": 12 }
                },
                "children": [
                    {
                        "type": "text-field",
                        "key": "reply-input",
                        "props": input_props
                    }
                ]
            })
        };

        let mut footer_buttons = Vec::new();
        if !issue.state.eq_ignore_ascii_case("closed") {
            let close_label = if draft.trim().is_empty() {
                strings.reply_close_button.as_str()
            } else {
                strings.reply_close_with_comment_button.as_str()
            };
            footer_buttons.push(build_action_pill(
                "close-issue-btn",
                close_label,
                submitting,
                "submit_and_close",
                json!("$surface"),
                json!("$border"),
                json!("$text"),
                json!("$hover"),
                json!("$border"),
                json!("$selected"),
                json!("$border"),
            ));
        }
        let submit_label = if submitting {
            strings.reply_submitting_button.as_str()
        } else {
            strings.reply_submit_button.as_str()
        };
        footer_buttons.push(build_action_pill(
            "submit-comment",
            submit_label,
            submitting,
            "submit_reply",
            json!("#238636"),
            json!("#2ea043"),
            json!("#ffffff"),
            json!("#2ea043"),
            json!("#2ea043"),
            json!("#1f7a31"),
            json!("#1f7a31"),
        ));

        root_children.push(json!({
            "type": "form",
            "key": "reply-form",
            "props": {
                "submitting": submitting,
                "disabled": submitting,
                "onSubmit": { "$handler": "submit_reply" },
                "style": {
                    "gap": 10,
                    "alignItems": "stretch"
                }
            },
            "children": [
                {
                    "type": "column",
                    "key": "reply-card",
                    "props": {
                        "style": {
                            "borderColor": "$border",
                            "borderWidth": 1,
                            "borderRadius": 8,
                            "backgroundColor": "$surface",
                            "alignItems": "stretch"
                        }
                    },
                    "children": [
                        {
                            "type": "row",
                            "props": {
                                "style": {
                                    "padding": { "horizontal": 12, "vertical": 6 },
                                    "justifyContent": "space-between",
                                    "alignItems": "center",
                                    "borderColor": "$border",
                                    "borderBottomWidth": 1
                                }
                            },
                            "children": editor_header_children
                        },
                        editor_body,
                        {
                            "type": "row",
                            "props": {
                                "style": {
                                    "padding": { "horizontal": 12, "vertical": 6 },
                                    "borderColor": "$border",
                                    "borderTopWidth": 1,
                                    "alignItems": "center"
                                }
                            },
                            "children": [
                                {
                                    "type": "text",
                                    "props": {
                                        "text": strings.reply_hint,
                                        "style": {
                                            "fontSize": 11,
                                            "color": "$textSecondary"
                                        }
                                    }
                                }
                            ]
                        }
                    ]
                },
                {
                    "type": "row",
                    "key": "reply-actions",
                    "props": {
                        "style": {
                            "justifyContent": "end",
                            "alignItems": "center",
                            "gap": 8
                        }
                    },
                    "children": footer_buttons
                }
            ]
        }));

        if !filtered_mentions.is_empty() && !is_preview_tab {
            let author_avatars =
                collect_author_avatars(issue, comments, viewer_login, viewer_avatar_url);
            let mut popup_children = vec![json!({
                "type": "row",
                "props": {
                    "style": {
                        "justifyContent": "space-between",
                        "alignItems": "center",
                        "padding": { "horizontal": 6, "vertical": 2 }
                    }
                },
                "children": [
                    {
                        "type": "text",
                        "props": {
                            "text": strings.reply_mention_label,
                            "style": {
                                "fontSize": 11,
                                "fontWeight": "semibold",
                                "color": "$textSecondary"
                            }
                        }
                    },
                    {
                        "type": "row",
                        "key": "close-mentions",
                        "props": {
                            "label": "×",
                            "onPress": { "$handler": "close_mentions" },
                            "style": {
                                "padding": { "horizontal": 6, "vertical": 2 },
                                "borderRadius": 4,
                                "alignItems": "center"
                            },
                            "hoverStyle": {
                                "backgroundColor": "$hover"
                            }
                        },
                        "children": [
                            {
                                "type": "text",
                                "props": {
                                    "text": "×",
                                    "style": {
                                        "fontSize": 13,
                                        "color": "$textSecondary"
                                    }
                                }
                            }
                        ]
                    }
                ]
            })];

            let selected_idx = mention_selected_index.min(filtered_mentions.len() - 1);
            for (idx, login) in filtered_mentions.iter().enumerate() {
                let is_selected = idx == selected_idx;
                let mut item_children = Vec::new();
                let av_url = author_avatars
                    .get(&login.to_ascii_lowercase())
                    .map(String::as_str);
                if let Some(img) = avatar_node(av_url, image_map) {
                    item_children.push(img);
                }
                item_children.push(json!({
                    "type": "text",
                    "props": {
                        "text": format!("@{login}"),
                        "style": {
                            "fontSize": 13,
                            "fontWeight": "semibold",
                            "color": if is_selected { "$selectedText" } else { "$text" }
                        }
                    }
                }));
                item_children.push(json!({
                    "type": "spacer"
                }));
                let mut row_style = json!({
                    "padding": { "horizontal": 8, "vertical": 6 },
                    "gap": 8,
                    "alignItems": "center",
                    "borderRadius": 6
                });
                if is_selected {
                    row_style["backgroundColor"] = json!("$selected");
                }
                popup_children.push(json!({
                    "type": "row",
                    "key": format!("mention:{login}"),
                    "props": {
                        "onPress": { "$handler": "pick_mention" },
                        "style": row_style,
                        "hoverStyle": {
                            "backgroundColor": if is_selected { "$selected" } else { "$hover" }
                        },
                        "pressedStyle": {
                            "backgroundColor": "$selected"
                        }
                    },
                    "children": item_children
                }));
            }

            popup_node = Some(json!({
                "type": "column",
                "key": "mention-popup",
                "props": {
                    "style": {
                        "left": 28,
                        "bottom": 72,
                        "width": 200,
                        "floating": true,
                        "shadow": "md",
                        "backgroundColor": "$surface",
                        "borderColor": "$border",
                        "borderWidth": 1,
                        "borderRadius": 8,
                        "padding": 6,
                        "gap": 2,
                        "alignItems": "stretch"
                    }
                },
                "children": popup_children
            }));
        }
    }

    let scroll_style = if include_reply_box {
        json!({ "left": 0, "right": 0, "top": 0, "bottom": 0 })
    } else {
        json!({})
    };

    let scroll_node = json!({
        "type": "scroll",
        "key": "issue-scroll",
        "props": {
            "style": scroll_style
        },
        "children": [
            {
                "type": "column",
                "key": "issue-root",
                "props": {
                    "style": {
                        "padding": { "top": 16, "right": 20, "bottom": 16, "left": 16 },
                        "gap": 12,
                        "alignItems": "stretch"
                    }
                },
                "children": root_children
            }
        ]
    });

    let root = if let Some(popup) = popup_node {
        json!({
            "type": "stack",
            "key": "issue-detail-stack",
            "props": {
                "shortcuts": [
                    { "key": "down", "onPress": { "$handler": "mention_next" } },
                    { "key": "up", "onPress": { "$handler": "mention_prev" } },
                    { "key": "enter", "onPress": { "$handler": "mention_confirm" } },
                    { "key": "tab", "onPress": { "$handler": "mention_confirm" } },
                    { "key": "escape", "onPress": { "$handler": "close_mentions" } }
                ]
            },
            "children": [scroll_node, popup]
        })
    } else if include_reply_box {
        json!({
            "type": "stack",
            "key": "issue-detail-stack",
            "children": [scroll_node]
        })
    } else {
        scroll_node
    };

    json!({
        "version": 1,
        "root": root
    })
    .to_string()
}

fn render_state_preview(state: &IssueViewState, doc_id: &str, now: i64) -> WoxPreview {
    let data = build_issue_woxview_json(
        &state.issue,
        &state.repo_full_name,
        &state.comments,
        &state.strings,
        &state.image_map,
        now,
        true,
        &state.viewer_login,
        state.viewer_avatar_url.as_deref(),
        &state.draft,
        state.revision,
        &state.active_tab,
        state.show_mentions,
        state.dismissed_mention_at,
        state.mention_selected_index,
        state.submitting,
        &state.error,
    );
    let tags = build_issue_preview_tags(&state.issue, &state.repo_full_name, &state.strings, now);
    WoxPreview::wox_view(doc_id, data).with_tags(tags)
}

fn push_preview_update(
    ctx: &Context,
    api: &WoxApi,
    result_id: &str,
    doc_id: &str,
    state: &IssueViewState,
) {
    let preview = render_state_preview(state, doc_id, now_ms());
    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
}

#[allow(clippy::too_many_arguments)]
pub fn build_issue_preview(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
    repo_full_name: &str,
    viewer_login: &str,
    viewer_avatar_url: Option<&str>,
    comments: &[GitHubIssueComment],
    include_reply_box: bool,
    strings: IssueViewStrings,
    now: i64,
) -> WoxPreview {
    let tags = build_issue_preview_tags(issue, repo_full_name, &strings, now);
    let image_urls = collect_issue_image_urls(issue, comments, viewer_avatar_url);
    let image_map = fetch_cached_images(ctx, api, &image_urls);

    if !include_reply_box {
        let data = build_issue_woxview_json(
            issue,
            repo_full_name,
            comments,
            &strings,
            &image_map,
            now,
            false,
            viewer_login,
            viewer_avatar_url,
            "",
            0,
            "write",
            false,
            None,
            0,
            false,
            "",
        );
        return WoxPreview::wox_view(
            format!("github-issue-static:{repo_full_name}#{}", issue.number),
            data,
        )
        .with_tags(tags);
    }

    let (owner, repo) = repo_full_name.split_once('/').unwrap_or(("", ""));
    let owner = owner.to_string();
    let repo = repo.to_string();
    let doc_id = format!(
        "github-issue:{}:{repo_full_name}:{}",
        ctx.query_id, issue.number
    );
    let initial_data = build_issue_woxview_json(
        issue,
        repo_full_name,
        comments,
        &strings,
        &image_map,
        now,
        true,
        viewer_login,
        viewer_avatar_url,
        "",
        0,
        "write",
        false,
        None,
        0,
        false,
        "",
    );

    let state = Arc::new(Mutex::new(IssueViewState {
        settings: settings.clone(),
        owner,
        repo,
        repo_full_name: repo_full_name.to_string(),
        viewer_login: viewer_login.to_string(),
        viewer_avatar_url: viewer_avatar_url.map(ToString::to_string),
        issue: issue.clone(),
        comments: comments.to_vec(),
        strings,
        image_map,
        draft: String::new(),
        revision: 0,
        active_tab: "write".to_string(),
        show_mentions: false,
        dismissed_mention_at: None,
        mention_selected_index: 0,
        submitting: false,
        error: String::new(),
    }));

    api.wox_view_preview(
        doc_id.clone(),
        initial_data,
        move |ctx, api, result_id, _doc_id, event: WoxViewPreviewEvent| {
            if matches!(event.event_type.as_str(), "show" | "hide") {
                return;
            }
            match event.handler.as_str() {
                "draft_changed" => {
                    let next = event
                        .args
                        .as_array()
                        .and_then(|arr| arr.first())
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let preview_update = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        let was_empty = guard.draft.trim().is_empty();
                        let prev_active_prefix =
                            active_mention_query(&guard.draft).map(|(i, p)| (i, p.to_string()));
                        let (_, prev_mentions) = mention_suggestions_for_state(&guard);
                        let had_error = !guard.error.is_empty();
                        guard.draft = next;
                        let is_empty = guard.draft.trim().is_empty();
                        if had_error && !is_empty {
                            guard.error.clear();
                        }
                        let next_active_prefix =
                            active_mention_query(&guard.draft).map(|(i, p)| (i, p.to_string()));
                        if next_active_prefix.as_ref().map(|(i, _)| *i) != guard.dismissed_mention_at
                        {
                            guard.dismissed_mention_at = None;
                        }
                        let (_, next_mentions) = mention_suggestions_for_state(&guard);
                        if prev_active_prefix != next_active_prefix || next_mentions.is_empty() {
                            guard.mention_selected_index = 0;
                        } else {
                            guard.mention_selected_index =
                                guard.mention_selected_index.min(next_mentions.len() - 1);
                        }
                        if prev_mentions != next_mentions
                            || was_empty != is_empty
                            || (had_error && guard.error.is_empty())
                        {
                            Some(render_state_preview(&guard, &doc_id, now_ms()))
                        } else {
                            None
                        }
                    };
                    if let Some(preview) = preview_update {
                        api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                    }
                }
                "tab_write" => {
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        guard.active_tab = "write".to_string();
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "tab_preview" => {
                    let (urls_to_fetch, preview_initial) = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        guard.active_tab = "preview".to_string();
                        guard.show_mentions = false;
                        guard.dismissed_mention_at = None;
                        guard.mention_selected_index = 0;
                        let mut urls = Vec::new();
                        for seg in parse_body_segments(&guard.draft) {
                            if let BodySegment::Image { url, .. } = seg {
                                if !guard.image_map.contains_key(&url) {
                                    urls.push(url);
                                }
                            }
                        }
                        (urls, render_state_preview(&guard, &doc_id, now_ms()))
                    };
                    if !urls_to_fetch.is_empty() {
                        let extra = fetch_cached_images(ctx, api, &urls_to_fetch);
                        if !extra.is_empty() {
                            if let Ok(mut guard) = state.lock() {
                                guard.image_map.extend(extra);
                                push_preview_update(ctx, api, &result_id, &doc_id, &guard);
                            }
                            return;
                        }
                    }
                    api.update_result(
                        ctx,
                        UpdatableResult::new(result_id).with_preview(preview_initial),
                    );
                }
                "toggle_mentions" => {
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        let (_, visible) = mention_suggestions_for_state(&guard);
                        if !visible.is_empty() {
                            guard.show_mentions = false;
                            guard.dismissed_mention_at =
                                active_mention_query(&guard.draft).map(|(i, _)| i);
                        } else {
                            guard.show_mentions = true;
                            guard.dismissed_mention_at = None;
                        }
                        guard.mention_selected_index = 0;
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "close_mentions" => {
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        guard.show_mentions = false;
                        guard.dismissed_mention_at =
                            active_mention_query(&guard.draft).map(|(i, _)| i);
                        guard.mention_selected_index = 0;
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "mention_next" => {
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        let (_, visible) = mention_suggestions_for_state(&guard);
                        if visible.is_empty() {
                            return;
                        }
                        guard.mention_selected_index =
                            (guard.mention_selected_index + 1) % visible.len();
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "mention_prev" => {
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        let (_, visible) = mention_suggestions_for_state(&guard);
                        if visible.is_empty() {
                            return;
                        }
                        guard.mention_selected_index = if guard.mention_selected_index == 0 {
                            visible.len() - 1
                        } else {
                            guard.mention_selected_index - 1
                        };
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "mention_confirm" => {
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        let (_, visible) = mention_suggestions_for_state(&guard);
                        let Some(login) = visible
                            .get(guard.mention_selected_index)
                            .or_else(|| visible.first())
                            .cloned()
                        else {
                            return;
                        };
                        guard.draft = apply_mention_to_draft(&guard.draft, &login);
                        guard.revision += 1;
                        guard.show_mentions = false;
                        guard.dismissed_mention_at = None;
                        guard.mention_selected_index = 0;
                        guard.error.clear();
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "pick_mention" => {
                    let Some(login) = event.key.strip_prefix("mention:") else {
                        return;
                    };
                    let preview = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        guard.draft = apply_mention_to_draft(&guard.draft, login);
                        guard.revision += 1;
                        guard.show_mentions = false;
                        guard.dismissed_mention_at = None;
                        guard.mention_selected_index = 0;
                        guard.error.clear();
                        render_state_preview(&guard, &doc_id, now_ms())
                    };
                    api.update_result(ctx, UpdatableResult::new(result_id).with_preview(preview));
                }
                "submit_reply" | "submit_and_close" => {
                    let close_after = event.handler == "submit_and_close";
                    let submitted_body = if close_after {
                        None
                    } else {
                        event
                            .args
                            .as_array()
                            .and_then(|arr| arr.first())
                            .and_then(|obj| obj.get("body"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    };

                    let (settings_snap, owner_snap, repo_snap, issue_snap, body_text) = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        if guard.submitting {
                            return;
                        }
                        if let Some(b) = submitted_body {
                            guard.draft = b;
                        }
                        let trimmed = guard.draft.trim().to_string();
                        if trimmed.is_empty() && !close_after {
                            guard.error = guard.strings.notify_reply_empty.clone();
                            push_preview_update(ctx, api, &result_id, &doc_id, &guard);
                            api.show_toast_msg(
                                ctx,
                                ShowToastMsgOption::new(guard.strings.notify_reply_empty.clone()),
                            );
                            return;
                        }
                        guard.submitting = true;
                        guard.error.clear();
                        let preview = render_state_preview(&guard, &doc_id, now_ms());
                        let snapshot = (
                            guard.settings.clone(),
                            guard.owner.clone(),
                            guard.repo.clone(),
                            guard.issue.clone(),
                            trimmed,
                        );
                        drop(guard);
                        api.update_result(
                            ctx,
                            UpdatableResult::new(&result_id).with_preview(preview),
                        );
                        snapshot
                    };

                    let mut posted_comment: Option<GitHubIssueComment> = None;
                    if !body_text.is_empty() {
                        match create_issue_comment(
                            ctx,
                            api,
                            &settings_snap,
                            &owner_snap,
                            &repo_snap,
                            issue_snap.number,
                            &body_text,
                        ) {
                            Ok(c) => posted_comment = Some(c),
                            Err(err) => {
                                let preview = {
                                    let Ok(mut guard) = state.lock() else {
                                        return;
                                    };
                                    guard.submitting = false;
                                    guard.error = err.clone();
                                    render_state_preview(&guard, &doc_id, now_ms())
                                };
                                api.update_result(
                                    ctx,
                                    UpdatableResult::new(&result_id).with_preview(preview),
                                );
                                api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                                return;
                            }
                        }
                    }

                    let mut closed_ok = false;
                    if close_after {
                        if let Err(err) =
                            close_issue(ctx, api, &settings_snap, &issue_snap, "completed")
                        {
                            let preview = {
                                let Ok(mut guard) = state.lock() else {
                                    return;
                                };
                                if let Some(c) = posted_comment {
                                    guard.comments.push(c);
                                    guard.issue.comments += 1;
                                    guard.draft.clear();
                                    guard.revision += 1;
                                }
                                guard.show_mentions = false;
                                guard.submitting = false;
                                guard.error = err.clone();
                                render_state_preview(&guard, &doc_id, now_ms())
                            };
                            api.update_result(
                                ctx,
                                UpdatableResult::new(&result_id).with_preview(preview),
                            );
                            api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                            return;
                        }
                        closed_ok = true;
                    }

                    let mut extra_urls = Vec::new();
                    if let Some(c) = posted_comment.as_ref() {
                        if let Some(u) = c.user.as_ref() {
                            if !u.avatar_url.trim().is_empty() {
                                extra_urls.push(get_sized_avatar_url(&u.avatar_url, 40));
                            }
                        }
                        if let Some(b) = c.body.as_deref() {
                            for seg in parse_body_segments(b) {
                                if let BodySegment::Image { url, .. } = seg {
                                    extra_urls.push(url);
                                }
                            }
                        }
                    }
                    let extra_images = if extra_urls.is_empty() {
                        HashMap::new()
                    } else {
                        fetch_cached_images(ctx, api, &extra_urls)
                    };

                    let (preview, toast) = {
                        let Ok(mut guard) = state.lock() else {
                            return;
                        };
                        guard.image_map.extend(extra_images);
                        if let Some(comment) = posted_comment {
                            if !comment.created_at.is_empty() {
                                guard.issue.updated_at = comment.created_at.clone();
                            }
                            guard.comments.push(comment);
                            guard.issue.comments += 1;
                            guard.draft.clear();
                            guard.revision += 1;
                        }
                        if closed_ok {
                            guard.issue.state = "closed".to_string();
                            guard.issue.state_reason = Some("completed".to_string());
                        }
                        guard.active_tab = "write".to_string();
                        guard.show_mentions = false;
                        guard.dismissed_mention_at = None;
                        guard.mention_selected_index = 0;
                        guard.submitting = false;
                        guard.error.clear();
                        let toast = if closed_ok && !body_text.is_empty() {
                            format_template(
                                &guard.strings.notify_replied_and_closed_template,
                                &guard.issue.number.to_string(),
                            )
                        } else if closed_ok {
                            format_template(
                                &guard.strings.notify_closed_template,
                                &guard.issue.number.to_string(),
                            )
                        } else {
                            format_template(
                                &guard.strings.notify_replied_template,
                                &guard.issue.number.to_string(),
                            )
                        };
                        (render_state_preview(&guard, &doc_id, now_ms()), toast)
                    };
                    api.update_result(ctx, UpdatableResult::new(&result_id).with_preview(preview));
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(toast));
                    api.refresh_query(
                        ctx,
                        RefreshQueryParam::default().preserve_selected_index(true),
                    );
                }
                _ => {}
            }
        },
    )
    .with_tags(tags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GitHubLabel, GitHubUser};

    fn make_test_strings() -> IssueViewStrings {
        IssueViewStrings {
            unknown_author: "Unknown".into(),
            no_description: "No description provided.".into(),
            opened_ago_template: "opened %s".into(),
            commented_ago_template: "commented %s".into(),
            state_open: "Open".into(),
            state_closed: "Closed".into(),
            state_closed_completed: "Closed as completed".into(),
            state_closed_not_planned: "Closed as not planned".into(),
            preview_state: "State".into(),
            preview_repository: "Repository".into(),
            preview_comments: "Comments".into(),
            preview_updated: "Updated".into(),
            preview_updated_template: "Updated %s".into(),
            preview_author: "Author".into(),
            preview_assignees: "Assignees".into(),
            preview_assigned_template: "Assigned %s".into(),
            preview_labels: "Labels".into(),
            comment_single: "1 comment".into(),
            comments_plural_template: "%s comments".into(),
            reply_tab_write: "Write".into(),
            reply_tab_preview: "Preview".into(),
            reply_preview_empty: "Nothing to preview".into(),
            reply_placeholder: "Add your comment here, be kind".into(),
            reply_hint: "Markdown supported".into(),
            reply_mention_label: "Mention:".into(),
            reply_submit_button: "Comment".into(),
            reply_close_button: "Close issue".into(),
            reply_close_with_comment_button: "Close with comment".into(),
            reply_submitting_button: "Posting...".into(),
            notify_reply_empty: "Comment cannot be empty".into(),
            notify_replied_template: "Posted comment on issue #%s".into(),
            notify_replied_and_closed_template: "Commented and closed issue #%s".into(),
            notify_closed_template: "Closed issue #%s as completed".into(),
        }
    }

    #[test]
    fn parses_html_and_markdown_images_from_body() {
        let body = "Before text:\n\n<img width=\"994\" height=\"198\" alt=\"screenshot\" src=\"https://github.com/user-attachments/assets/abc\" />\n\nMiddle ![diagram](https://github.com/user-attachments/assets/def) end";
        let segs = parse_body_segments(body);
        assert_eq!(segs.len(), 5);
        assert_eq!(segs[0], BodySegment::Markdown("Before text:".into()));
        assert_eq!(
            segs[1],
            BodySegment::Image {
                url: "https://github.com/user-attachments/assets/abc".into(),
                alt: "screenshot".into(),
                width: Some(994),
                height: Some(198),
            }
        );
        assert_eq!(segs[2], BodySegment::Markdown("Middle".into()));
        assert_eq!(
            segs[3],
            BodySegment::Image {
                url: "https://github.com/user-attachments/assets/def".into(),
                alt: "diagram".into(),
                width: None,
                height: None,
            }
        );
        assert_eq!(segs[4], BodySegment::Markdown("end".into()));
        assert_eq!(fit_body_image_dimensions(Some(994), Some(198)), (640, 127));
        assert_eq!(
            fit_body_image_dimensions(Some(2400), Some(1520)),
            (568, 360)
        );
    }

    #[test]
    fn mention_helpers_collect_filter_and_apply() {
        let issue = GitHubIssue {
            number: 4841,
            title: "Deduplicate apps".into(),
            state: "open".into(),
            user: Some(GitHubUser {
                login: "tomsquest".into(),
                avatar_url: String::new(),
            }),
            assignees: vec![GitHubUser {
                login: "qianlifeng".into(),
                avatar_url: String::new(),
            }],
            ..Default::default()
        };
        let comments = vec![
            GitHubIssueComment {
                id: 1,
                body: Some("hi".into()),
                created_at: "2026-12-16T00:00:00Z".into(),
                user: Some(GitHubUser {
                    login: "alice".into(),
                    avatar_url: String::new(),
                }),
            },
            GitHubIssueComment {
                id: 2,
                body: Some("hello".into()),
                created_at: "2026-12-16T01:00:00Z".into(),
                user: Some(GitHubUser {
                    login: "qianlifeng".into(),
                    avatar_url: String::new(),
                }),
            },
        ];

        let cands = collect_issue_mention_candidates(&issue, &comments, "qianlifeng");
        assert_eq!(cands, vec!["alice", "tomsquest", "qianlifeng"]);

        assert_eq!(active_mention_query("@al"), Some((0, "al")));
        assert_eq!(active_mention_query("hello @tom"), Some((6, "tom")));
        assert_eq!(active_mention_query("foo@bar"), None);
        assert_eq!(active_mention_query("hi @a b"), None);

        assert_eq!(filter_mention_candidates(&cands, "to"), vec!["tomsquest"]);
        assert_eq!(
            apply_mention_to_draft("Thanks @to", "tomsquest"),
            "Thanks @tomsquest "
        );
        assert_eq!(apply_mention_to_draft("Hello", "alice"), "Hello @alice ");
    }

    #[test]
    fn builds_valid_woxview_json_with_floating_mention_popup_and_github_reply() {
        let issue = GitHubIssue {
            number: 4841,
            title: "Deduplicate apps".into(),
            body: Some("### Problem\n<img width=\"653\" height=\"233\" alt=\"img\" src=\"https://github.com/user-attachments/assets/abc\" />".into()),
            state: "open".into(),
            user: Some(GitHubUser {
                login: "tomsquest".into(),
                avatar_url: "https://avatars.githubusercontent.com/u/1".into(),
            }),
            labels: vec![GitHubLabel {
                name: "bug".into(),
                color: "d73a4a".into(),
            }],
            created_at: "2026-12-16T00:00:00Z".into(),
            updated_at: "2026-12-16T08:00:00Z".into(),
            ..Default::default()
        };
        let mut image_map = HashMap::new();
        image_map.insert(
            "https://avatars.githubusercontent.com/u/1?s=40".into(),
            "/tmp/avatar.png".into(),
        );
        image_map.insert(
            "https://github.com/user-attachments/assets/abc".into(),
            "/tmp/shot.png".into(),
        );

        let strings = make_test_strings();
        let json_str = build_issue_woxview_json(
            &issue,
            "wox-launcher/wox",
            &[],
            &strings,
            &image_map,
            1_797_465_555_000,
            true,
            "qianlifeng",
            None,
            "Hi @tom",
            1,
            "write",
            false,
            None,
            0,
            false,
            "",
        );
        let parsed: Value = serde_json::from_str(&json_str).expect("valid JSON");
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["root"]["type"], "stack");
        let shortcuts = parsed["root"]["props"]["shortcuts"]
            .as_array()
            .expect("popup shortcuts");
        assert_eq!(shortcuts.len(), 5);
        assert_eq!(shortcuts[0]["key"], "down");
        assert_eq!(shortcuts[1]["key"], "up");
        assert_eq!(shortcuts[2]["key"], "enter");
        assert_eq!(shortcuts[3]["key"], "tab");
        assert_eq!(shortcuts[4]["key"], "escape");

        let stack_children = parsed["root"]["children"].as_array().expect("stack children");
        assert_eq!(stack_children.len(), 2);
        assert_eq!(stack_children[0]["type"], "scroll");
        assert_eq!(stack_children[1]["key"], "mention-popup");
        assert_eq!(stack_children[1]["props"]["style"]["width"], 200);
        assert_eq!(stack_children[1]["props"]["style"]["floating"], true);
        assert_eq!(
            stack_children[1]["children"][1]["key"],
            "mention:tomsquest"
        );
        assert_eq!(
            stack_children[1]["children"][1]["props"]["style"]["backgroundColor"],
            "$selected"
        );
        assert_eq!(
            stack_children[1]["children"][1]["children"][1]["props"]["style"]["color"],
            "$selectedText"
        );
        assert_eq!(
            stack_children[1]["children"][1]["children"]
                .as_array()
                .expect("item children")
                .last()
                .expect("trailing spacer")["type"],
            "spacer"
        );

        let dismissed_json = build_issue_woxview_json(
            &issue,
            "wox-launcher/wox",
            &[],
            &strings,
            &image_map,
            1_797_465_555_000,
            true,
            "qianlifeng",
            None,
            "Hi @tom",
            1,
            "write",
            false,
            Some(3),
            0,
            false,
            "",
        );
        let dismissed_parsed: Value = serde_json::from_str(&dismissed_json).expect("valid JSON");
        assert_eq!(
            dismissed_parsed["root"]["children"]
                .as_array()
                .expect("stack children")
                .len(),
            1
        );
        assert!(dismissed_parsed["root"]["props"].is_null());

        let second_selected_json = build_issue_woxview_json(
            &issue,
            "wox-launcher/wox",
            &[],
            &strings,
            &image_map,
            1_797_465_555_000,
            true,
            "qianlifeng",
            None,
            "Hi @",
            1,
            "write",
            false,
            None,
            1,
            false,
            "",
        );
        let second_parsed: Value = serde_json::from_str(&second_selected_json).expect("valid JSON");
        let second_popup = &second_parsed["root"]["children"][1]["children"];
        assert_eq!(second_popup[2]["key"], "mention:qianlifeng");
        assert_eq!(
            second_popup[2]["props"]["style"]["backgroundColor"],
            "$selected"
        );
        assert_eq!(
            second_popup[2]["children"][0]["props"]["style"]["color"],
            "$selectedText"
        );

        let scroll_children = stack_children[0]["children"][0]["children"]
            .as_array()
            .expect("root children");
        let issue_meta = &scroll_children[0]["children"][1];
        let state_pill = &issue_meta["children"][0];
        assert_eq!(state_pill["key"], "issue-state-pill");
        assert_eq!(state_pill["props"]["style"]["backgroundColor"], "#238636");
        assert_eq!(
            state_pill["children"][0]["props"]["style"]["color"],
            "#ffffff"
        );

        let reply_form = scroll_children
            .iter()
            .find(|n| n["key"] == "reply-form")
            .expect("reply-form");
        let reply_actions = &reply_form["children"][1]["children"];
        let close_btn = &reply_actions[0];
        assert_eq!(close_btn["key"], "close-issue-btn");
        assert_eq!(close_btn["props"]["onPress"]["$handler"], "submit_and_close");
        assert_eq!(close_btn["props"]["style"]["borderWidth"], 1);
        assert_eq!(close_btn["props"]["style"]["backgroundColor"], "$surface");
        assert_eq!(close_btn["props"]["hoverStyle"]["backgroundColor"], "$hover");
        assert_eq!(close_btn["props"]["hoverStyle"]["borderColor"], "$border");

        let comment_btn = &reply_actions[1];
        assert_eq!(comment_btn["key"], "submit-comment");
        assert_eq!(comment_btn["props"]["onPress"]["$handler"], "submit_reply");
        assert_eq!(comment_btn["props"]["style"]["backgroundColor"], "#238636");
        assert_eq!(
            comment_btn["children"][0]["props"]["style"]["color"],
            "#ffffff"
        );

        let body_image = &scroll_children[1]["children"][1]["children"][1];
        assert_eq!(body_image["type"], "image");
        assert_eq!(body_image["props"]["fit"], "contain");
        assert_eq!(body_image["props"]["style"]["alignSelf"], "start");
        assert!(body_image["props"]["style"]["borderRadius"].is_null());
    }
}
