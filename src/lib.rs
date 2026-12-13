mod format;
mod github;
mod icons;
mod query;
mod settings;
mod tools;
mod types;
mod widget;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use wox_plugin::{
    export_wox_plugin, AttentionAction, Context, CopyParams, InitParams,
    InvokePluginToolHandlerOption, InvokePluginToolHandlerResult, LogLevel, OpenUrlOption,
    PlainQuery, PluginResult, PushAttentionRequest, Query, QueryLayout, QueryRefinement,
    QueryRefinementOption, QueryResponse, QueryResult, QueryResultAction, QueryResultRestore,
    QueryResultTail, RefreshQueryParam, RestoreQueryResultRequest, ShowToastMsgOption, WoxApi,
    WoxImage, WoxPlugin, WoxPreview, WoxPreviewType,
};

use crate::format::{
    build_notification_url, format_compact_issue_date, format_github_issue_html,
    get_notification_reason_translation_key, get_notification_type_translation_key,
    get_sized_avatar_url, now_ms, IssueCommentHtmlInput,
};
use crate::github::{
    accept_repository_invitation, assign_issue_to_viewer, close_issue, compare_issues,
    compare_starred_repos, get_issue_assignee_logins, get_issue_by_ref,
    get_issue_by_ref_optional, get_issue_repository_full_name, get_my_issues,
    get_notification_thread_optional, get_repository_optional, get_subject_state,
    init_github_caches, invalidate_issue_caches, invalidate_notification_caches,
    invalidate_starred_caches, invalidate_user_list_caches, list_issue_comments,
    list_notifications, list_starred_repos, list_user_list_items, list_user_lists,
    mark_all_notifications_as_read, mark_notification_as_done, mark_notification_as_read,
    matches_issue_search, matches_notification_search, matches_repository_search, reopen_issue,
    sync_starred_if_stale, unassign_issue_from_viewer, unsubscribe_from_notification,
};
use crate::icons::{
    icon_action_accept, icon_action_assign, icon_action_close, icon_action_copy,
    icon_action_done, icon_action_mark_read, icon_action_open_external, icon_action_reopen,
    icon_action_skip, icon_action_unassign, icon_action_unsubscribe, icon_comment, icon_github,
    icon_issue_closed, icon_issue_not_planned, icon_issue_open, icon_list,
    icon_notification_inbox, icon_notification_inbox_colored, icon_pull_request_closed,
    icon_pull_request_merged, icon_pull_request_open, icon_repository_tag, icon_star,
};
use crate::query::{
    build_issue_detail_query, build_list_detail_query, matches_user_list_search,
    parse_plugin_query, resolve_user_list_query, user_list_url,
};
use crate::settings::get_settings;
use crate::types::{
    GitHubIssue, GitHubNotification, GitHubRepository, GitHubUserList, IssueGroupFilter, IssueRef,
    IssueSort, ListItemSort, ParsedPluginQuery, PluginSettings, QueryMode, RepositoryFilterMode,
    StarredSort,
};

const TOKEN_SCOPES: &str = "repo notifications read:org read:user";
const CREATE_TOKEN_URL: &str = "https://github.com/settings/tokens/new?description=Wox%20GitHub%20Plugin&scopes=repo,read:org,read:user,notifications";

const REFINEMENT_ISSUE_STATE_ID: &str = "issue_state";
const REFINEMENT_ISSUE_SORT_ID: &str = "issue_sort";
const REFINEMENT_UNREAD_ID: &str = "notification_unread";
const REFINEMENT_TYPE_ID: &str = "notification_type";
const REFINEMENT_REPO_ID: &str = "notification_repo";
const REFINEMENT_STARRED_SORT_ID: &str = "starred_sort";
const REFINEMENT_LIST_SORT_ID: &str = "list_sort";

#[derive(Default)]
pub struct GithubPlugin;

static POLL_IN_FLIGHT: OnceLock<Mutex<bool>> = OnceLock::new();

fn poll_lock() -> &'static Mutex<bool> {
    POLL_IN_FLIGHT.get_or_init(|| Mutex::new(false))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebviewPreviewData {
    url: String,
    html: String,
    cache_key: String,
}

#[cfg(target_os = "macos")]
fn primary_hotkey(suffix: &str) -> String {
    format!("cmd+{suffix}")
}

#[cfg(not(target_os = "macos"))]
fn primary_hotkey(suffix: &str) -> String {
    format!("ctrl+{suffix}")
}

fn tf(ctx: &Context, api: &WoxApi, key: &str, args: &[&str]) -> String {
    let mut text = api.get_translation(ctx, key);
    for arg in args {
        if let Some(pos) = text.find("%s") {
            text.replace_range(pos..pos + 2, arg);
        }
    }
    text
}

fn make_webview_preview(html: String, cache_key: String) -> WoxPreview {
    let data = WebviewPreviewData {
        url: String::new(),
        html,
        cache_key,
    };
    WoxPreview {
        preview_type: WoxPreviewType::WebView,
        preview_data: serde_json::to_string(&data).unwrap_or_default(),
        ..Default::default()
    }
}

fn parse_multi_select(raw: Option<&String>) -> HashSet<String> {
    let Some(s) = raw else {
        return HashSet::new();
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return HashSet::new();
    }
    if trimmed.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
            return arr
                .into_iter()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect();
        }
    }
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn build_command_query_with_trigger(trigger_keyword: &str, command: &str) -> String {
    let trigger = if trigger_keyword.trim().is_empty() {
        "gh"
    } else {
        trigger_keyword.trim()
    };
    format!("{trigger} {command} ")
}

fn build_command_query(query: &Query, command: &str) -> String {
    build_command_query_with_trigger(&query.trigger_keyword, command)
}

fn empty_state_result(
    title: String,
    subtitle: String,
    group: String,
    group_score: i64,
    icon: WoxImage,
) -> QueryResult {
    let mut res = QueryResult::new(title);
    res.sub_title = subtitle;
    res.icon = icon;
    res.group = group;
    res.group_score = group_score;
    res
}

fn copy_action(
    ctx: &Context,
    api: &WoxApi,
    id: &str,
    name: &str,
    text: String,
    toast_msg: String,
    hotkey: Option<&str>,
) -> QueryResultAction {
    let mut action = api.action_with_id(ctx, id, name, move |ctx, api, _act| {
        api.copy(ctx, CopyParams::text(text.clone()));
        api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_msg.clone()));
    });
    action.icon = icon_action_copy();
    action.prevent_hide_after_action = true;
    if let Some(hk) = hotkey {
        action.hotkey = hk.to_string();
    }
    action
}

fn open_url_action(
    ctx: &Context,
    api: &WoxApi,
    id: &str,
    name: &str,
    url: String,
    is_default: bool,
    hotkey: Option<&str>,
) -> QueryResultAction {
    let mut action = api.action_with_id(ctx, id, name, move |ctx, api, _act| {
        let res = api.open_url(ctx, OpenUrlOption::new(url.clone()));
        if !res.success {
            let err = if res.err_msg.is_empty() {
                "Failed to open URL".to_string()
            } else {
                res.err_msg
            };
            api.log(ctx, LogLevel::Warning, format!("open_url failed: {err}"));
            api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
        }
    });
    action.icon = icon_action_open_external();
    action.is_default = is_default;
    if let Some(hk) = hotkey {
        action.hotkey = hk.to_string();
    }
    action
}

fn change_query_action(
    ctx: &Context,
    api: &WoxApi,
    query_text: String,
    name: String,
    icon: WoxImage,
    is_default: bool,
) -> QueryResultAction {
    let mut action = api.action(ctx, name, move |ctx, api, _act| {
        api.change_query(ctx, PlainQuery::input(query_text.clone()));
    });
    action.icon = icon;
    action.is_default = is_default;
    action.prevent_hide_after_action = true;
    action
}

fn get_issue_icon(issue: &GitHubIssue) -> WoxImage {
    if issue.state.eq_ignore_ascii_case("closed") {
        if issue.state_reason.as_deref() == Some("not_planned") {
            return icon_issue_not_planned();
        }
        return icon_issue_closed();
    }
    icon_issue_open()
}

fn get_issue_state_label(ctx: &Context, api: &WoxApi, issue: &GitHubIssue) -> String {
    if issue.state.eq_ignore_ascii_case("closed") {
        if issue.state_reason.as_deref() == Some("not_planned") {
            return api.get_translation(ctx, "issue_state_closed_not_planned");
        }
        if issue.state_reason.as_deref() == Some("completed") {
            return api.get_translation(ctx, "issue_state_closed_completed");
        }
        return api.get_translation(ctx, "issue_state_closed");
    }
    api.get_translation(ctx, "issue_state_open")
}

fn get_issue_group_title(ctx: &Context, api: &WoxApi, group: &str) -> String {
    let key = match group {
        "Created" => "group_created",
        "Assigned" => "group_assigned",
        "Mentioned" => "group_mentioned",
        "Recently Closed" => "group_recently_closed",
        _ => "group_issues",
    };
    api.get_translation(ctx, key)
}

fn get_notification_icon(n: &GitHubNotification) -> WoxImage {
    let state = get_subject_state(n.subject.url.as_deref());
    match n.subject.subject_type.as_str() {
        "PullRequest" => match state.as_deref() {
            Some("merged") => icon_pull_request_merged(),
            Some("closed") => icon_pull_request_closed(),
            _ => icon_pull_request_open(),
        },
        "Issue" => match state.as_deref() {
            Some("not_planned") => icon_issue_not_planned(),
            Some("closed") => icon_issue_closed(),
            _ => icon_issue_open(),
        },
        _ => icon_notification_inbox_colored(),
    }
}

fn setup_results(ctx: &Context, api: &WoxApi, query: &Query) -> Vec<QueryResult> {
    let title = api.get_translation(ctx, "setup_token_required_title");
    let subtitle = api.get_translation(ctx, "setup_token_required_subtitle");
    let preview_md = [
        format!("# {title}"),
        String::new(),
        api.get_translation(ctx, "setup_preview_line_1"),
        String::new(),
        tf(ctx, api, "setup_preview_line_2", &[TOKEN_SCOPES]),
        String::new(),
        api.get_translation(ctx, "setup_preview_line_3"),
    ]
    .join("\n");

    let mut preview = WoxPreview::markdown(preview_md);
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_scopes"),
        TOKEN_SCOPES.to_string(),
    );
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_setting_key"),
        "personalAccessToken".to_string(),
    );

    let mut res = QueryResult::new(title);
    res.id = "github-setup-token".to_string();
    res.sub_title = subtitle;
    res.icon = icon_github();
    res.group = api.get_translation(ctx, "group_setup");
    res.group_score = 400;
    res.preview = preview;
    res.actions = vec![
        open_url_action(
            ctx,
            api,
            "open-token-page",
            &api.get_translation(ctx, "action_open_token_page"),
            CREATE_TOKEN_URL.to_string(),
            true,
            None,
        ),
        copy_action(
            ctx,
            api,
            "copy-token-scopes",
            &api.get_translation(ctx, "action_copy_required_scopes"),
            TOKEN_SCOPES.to_string(),
            api.get_translation(ctx, "notify_copied_required_scopes"),
            None,
        ),
        change_query_action(
            ctx,
            api,
            build_command_query(query, "issues"),
            api.get_translation(ctx, "action_go_to_my_issues"),
            icon_issue_open(),
            false,
        ),
    ];
    vec![res]
}

fn build_home_entry_result(
    ctx: &Context,
    api: &WoxApi,
    trigger_keyword: &str,
    cmd: &str,
) -> Option<QueryResult> {
    let (id, title, sub_title, icon, action_label, action_icon) = match cmd {
        "issues" => (
            "home-issues",
            api.get_translation(ctx, "home_my_issues_title"),
            api.get_translation(ctx, "home_my_issues_subtitle"),
            icon_issue_open(),
            api.get_translation(ctx, "action_open_my_issues"),
            icon_issue_open(),
        ),
        "notifications" => (
            "home-notifications",
            api.get_translation(ctx, "home_notifications_title"),
            api.get_translation(ctx, "home_notifications_subtitle"),
            icon_notification_inbox_colored(),
            api.get_translation(ctx, "action_open_notifications"),
            icon_notification_inbox(),
        ),
        "starred" => (
            "home-starred",
            api.get_translation(ctx, "home_starred_title"),
            api.get_translation(ctx, "home_starred_subtitle"),
            icon_star(),
            api.get_translation(ctx, "action_open_starred"),
            icon_star(),
        ),
        "lists" => (
            "home-lists",
            api.get_translation(ctx, "home_lists_title"),
            api.get_translation(ctx, "home_lists_subtitle"),
            icon_list(),
            api.get_translation(ctx, "action_open_lists"),
            icon_list(),
        ),
        _ => return None,
    };

    let restore_data = HashMap::from([
        ("kind".to_string(), "home".to_string()),
        ("command".to_string(), cmd.to_string()),
        ("trigger".to_string(), trigger_keyword.to_string()),
    ]);

    let mut res = QueryResult::new(title);
    res.id = id.to_string();
    res.identity_key = format!("github:home:{cmd}");
    res.restore = Some(QueryResultRestore::new().with_data(restore_data));
    res.sub_title = sub_title;
    res.icon = icon;
    res.actions = vec![change_query_action(
        ctx,
        api,
        build_command_query_with_trigger(trigger_keyword, cmd),
        action_label,
        action_icon,
        true,
    )];
    Some(res)
}

fn build_home_results(ctx: &Context, api: &WoxApi, query: &Query, search: &str) -> Vec<QueryResult> {
    let lower_search = search.trim().to_ascii_lowercase();
    let mut results = Vec::new();
    for cmd in ["issues", "notifications", "starred", "lists"] {
        let Some(res) = build_home_entry_result(ctx, api, &query.trigger_keyword, cmd) else {
            continue;
        };
        if !lower_search.is_empty()
            && !res.title.to_ascii_lowercase().contains(&lower_search)
            && !res.sub_title.to_ascii_lowercase().contains(&lower_search)
        {
            continue;
        }
        results.push(res);
    }
    results
}

fn build_issue_preview(
    ctx: &Context,
    api: &WoxApi,
    issue: &GitHubIssue,
    repo_full_name: &str,
    state_text: &str,
    comments: &[crate::types::GitHubIssueComment],
    now: i64,
) -> WoxPreview {
    let unknown_author = api.get_translation(ctx, "issue_unknown_author");
    let author_login = issue
        .user
        .as_ref()
        .map(|u| u.login.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(unknown_author.as_str());
    let opened_ago = format_compact_issue_date(&issue.created_at, now);
    let opened_text = tf(
        ctx,
        api,
        "issue_opened_ago",
        &[if opened_ago.is_empty() {
            issue.created_at.as_str()
        } else {
            opened_ago.as_str()
        }],
    );

    let created_texts: Vec<String> = comments
        .iter()
        .map(|c| {
            let created = format_compact_issue_date(&c.created_at, now);
            tf(
                ctx,
                api,
                "issue_commented_ago",
                &[if created.is_empty() {
                    c.created_at.as_str()
                } else {
                    created.as_str()
                }],
            )
        })
        .collect();

    let comment_inputs: Vec<IssueCommentHtmlInput<'_>> = comments
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let author = c
                .user
                .as_ref()
                .map(|u| u.login.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(unknown_author.as_str());
            IssueCommentHtmlInput {
                author,
                avatar_url: c
                    .user
                    .as_ref()
                    .map(|u| u.avatar_url.as_str())
                    .filter(|u| !u.is_empty()),
                created_text: created_texts[i].as_str(),
                body: c.body.as_deref(),
            }
        })
        .collect();

    let html = format_github_issue_html(
        issue,
        repo_full_name,
        state_text,
        author_login,
        &opened_text,
        &api.get_translation(ctx, "issue_no_description"),
        &comment_inputs,
    );
    let cache_key = format!(
        "github-issue:{repo_full_name}#{}:{}:{}:{}",
        issue.number,
        issue.updated_at,
        issue.comments,
        comments.len()
    );
    let mut preview = make_webview_preview(html, cache_key);

    let assignees = get_issue_assignee_logins(issue);
    let none_text = api.get_translation(ctx, "issue_none");
    let assignees_text = if assignees.is_empty() {
        none_text.clone()
    } else {
        assignees
            .iter()
            .map(|l| format!("@{l}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let labels_text = {
        let names: Vec<&str> = issue
            .labels
            .iter()
            .map(|l| l.name.as_str())
            .filter(|n| !n.trim().is_empty())
            .collect();
        if names.is_empty() {
            none_text
        } else {
            names.join(", ")
        }
    };

    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_repository"),
        repo_full_name.to_string(),
    );
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_number"),
        format!("#{}", issue.number),
    );
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_state"),
        state_text.to_string(),
    );
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_author"),
        format!("@{author_login}"),
    );
    preview
        .preview_properties
        .insert(api.get_translation(ctx, "preview_assignees"), assignees_text);
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_comments"),
        issue.comments.to_string(),
    );
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_updated"),
        issue.updated_at.clone(),
    );
    preview
        .preview_properties
        .insert(api.get_translation(ctx, "preview_labels"), labels_text);
    preview
}

fn build_issue_actions(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
    repo_full_name: &str,
    viewer_login: &str,
    trigger_keyword: &str,
    include_view_issue: bool,
) -> Vec<QueryResultAction> {
    let mut actions = Vec::new();
    let scope = issue.id.to_string();
    let assignees = get_issue_assignee_logins(issue);
    let viewer_assigned = !viewer_login.is_empty()
        && assignees
            .iter()
            .any(|l| l.eq_ignore_ascii_case(viewer_login));

    if include_view_issue {
        let detail_query = build_issue_detail_query(trigger_keyword, repo_full_name, issue.number);
        let mut view_issue = api.action_with_id(
            ctx,
            format!("{scope}:view-issue"),
            &api.get_translation(ctx, "action_view_issue"),
            move |ctx, api, _act| {
                api.change_query(ctx, detail_query.clone());
            },
        );
        view_issue.icon = icon_comment();
        view_issue.is_default = true;
        view_issue.prevent_hide_after_action = true;
        actions.push(view_issue);
    }

    let open_hotkey = if include_view_issue {
        None
    } else {
        Some(primary_hotkey("enter"))
    };
    actions.push(open_url_action(
        ctx,
        api,
        &format!("{scope}:open-issue"),
        &api.get_translation(ctx, "action_open_in_browser"),
        issue.html_url.clone(),
        !include_view_issue,
        open_hotkey.as_deref(),
    ));

    actions.push(copy_action(
        ctx,
        api,
        &format!("{scope}:copy-issue-url"),
        &api.get_translation(ctx, "action_copy_issue_url"),
        issue.html_url.clone(),
        api.get_translation(ctx, "notify_copied_issue_url"),
        Some(&primary_hotkey("c")),
    ));

    actions.push(copy_action(
        ctx,
        api,
        &format!("{scope}:copy-issue-title"),
        &api.get_translation(ctx, "action_copy_issue_title"),
        issue.title.clone(),
        api.get_translation(ctx, "notify_copied_issue_title"),
        None,
    ));

    if !viewer_login.is_empty() {
        let settings_assign = settings.clone();
        let issue_assign = issue.clone();
        let label = if viewer_assigned {
            api.get_translation(ctx, "action_unassign_from_me")
        } else {
            api.get_translation(ctx, "action_assign_to_me")
        };
        let toast = if viewer_assigned {
            api.get_translation(ctx, "notify_unassigned_from_issue")
        } else {
            api.get_translation(ctx, "notify_assigned_to_issue")
        };
        let mut assign_action = api.action_with_id(
            ctx,
            format!("{scope}:toggle-assign"),
            label,
            move |ctx, api, _act| {
                let res = if viewer_assigned {
                    unassign_issue_from_viewer(ctx, api, &settings_assign, &issue_assign)
                } else {
                    assign_issue_to_viewer(ctx, api, &settings_assign, &issue_assign)
                };
                if let Err(err) = res {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(true));
            },
        );
        assign_action.icon = if viewer_assigned {
            icon_action_unassign()
        } else {
            icon_action_assign()
        };
        assign_action.hotkey = primary_hotkey("m");
        assign_action.prevent_hide_after_action = true;
        actions.push(assign_action);
    }

    let is_closed = issue.state.eq_ignore_ascii_case("closed");
    if is_closed {
        let settings_reopen = settings.clone();
        let issue_reopen = issue.clone();
        let toast = tf(
            ctx,
            api,
            "notify_reopened_issue",
            &[&issue.number.to_string()],
        );
        let mut reopen_action = api.action_with_id(
            ctx,
            format!("{scope}:reopen-issue"),
            &api.get_translation(ctx, "action_reopen_issue"),
            move |ctx, api, _act| {
                if let Err(err) = reopen_issue(ctx, api, &settings_reopen, &issue_reopen) {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(true));
            },
        );
        reopen_action.icon = icon_action_reopen();
        reopen_action.hotkey = primary_hotkey("r");
        reopen_action.prevent_hide_after_action = true;
        actions.push(reopen_action);
    } else {
        let settings_comp = settings.clone();
        let issue_comp = issue.clone();
        let toast_comp = tf(
            ctx,
            api,
            "notify_closed_issue_completed",
            &[&issue.number.to_string()],
        );
        let mut close_comp = api.action_with_id(
            ctx,
            format!("{scope}:close-completed"),
            &api.get_translation(ctx, "action_close_as_completed"),
            move |ctx, api, _act| {
                if let Err(err) = close_issue(ctx, api, &settings_comp, &issue_comp, "completed") {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_comp.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(true));
            },
        );
        close_comp.icon = icon_action_close();
        close_comp.hotkey = primary_hotkey("x");
        close_comp.prevent_hide_after_action = true;
        actions.push(close_comp);

        let settings_skip = settings.clone();
        let issue_skip = issue.clone();
        let toast_skip = tf(
            ctx,
            api,
            "notify_closed_issue_not_planned",
            &[&issue.number.to_string()],
        );
        let mut close_skip = api.action_with_id(
            ctx,
            format!("{scope}:close-not-planned"),
            &api.get_translation(ctx, "action_close_as_not_planned"),
            move |ctx, api, _act| {
                if let Err(err) = close_issue(ctx, api, &settings_skip, &issue_skip, "not_planned")
                {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_skip.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(true));
            },
        );
        close_skip.icon = icon_action_skip();
        close_skip.prevent_hide_after_action = true;
        actions.push(close_skip);
    }

    actions
}

fn build_issue_result(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
    group_title: &str,
    group_score: i64,
    viewer_login: &str,
    trigger_keyword: &str,
    comments: &[crate::types::GitHubIssueComment],
    include_view_issue: bool,
    now: i64,
) -> Option<QueryResult> {
    let repo_full_name = get_issue_repository_full_name(issue);
    if !repo_full_name.contains('/') {
        return None;
    }

    let state_text = get_issue_state_label(ctx, api, issue);
    let mut tails = vec![QueryResultTail::text(format!(
        "{repo_full_name}#{}",
        issue.number
    ))];
    let updated_compact = format_compact_issue_date(&issue.updated_at, now);
    if !updated_compact.is_empty() {
        tails.push(QueryResultTail::text(updated_compact));
    }
    if issue.comments > 0 {
        tails.push(QueryResultTail::image(icon_comment()));
        tails.push(QueryResultTail::text(issue.comments.to_string()));
    }

    let mut sub_parts = vec![format!("{repo_full_name}#{}", issue.number), state_text.clone()];
    let assignees = get_issue_assignee_logins(issue);
    if !assignees.is_empty() {
        sub_parts.push(
            assignees
                .iter()
                .map(|l| format!("@{l}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }

    let preview = build_issue_preview(ctx, api, issue, &repo_full_name, &state_text, comments, now);

    let restore_data = HashMap::from([
        ("kind".to_string(), "issue".to_string()),
        ("repo".to_string(), repo_full_name.clone()),
        ("number".to_string(), issue.number.to_string()),
        ("detail".to_string(), (!include_view_issue).to_string()),
        ("trigger".to_string(), trigger_keyword.to_string()),
    ]);

    let mut res = QueryResult::new(issue.title.clone());
    res.id = format!("issue:{repo_full_name}#{}", issue.number);
    res.identity_key = format!("github:issue:{repo_full_name}#{}", issue.number);
    res.restore = Some(
        QueryResultRestore::new()
            .with_data(restore_data)
            .with_dynamic(true),
    );
    res.sub_title = sub_parts.join(" · ");
    res.icon = get_issue_icon(issue);
    res.group = group_title.to_string();
    res.group_score = group_score;
    res.tails = tails;
    res.preview = preview;
    res.actions = build_issue_actions(
        ctx,
        api,
        settings,
        issue,
        &repo_full_name,
        viewer_login,
        trigger_keyword,
        include_view_issue,
    );
    Some(res)
}

fn query_issue_detail(
    ctx: &Context,
    api: &WoxApi,
    query: &Query,
    issue_ref: &IssueRef,
    settings: &PluginSettings,
) -> PluginResult<QueryResponse> {
    let issue = get_issue_by_ref(
        ctx,
        api,
        settings,
        &issue_ref.owner,
        &issue_ref.repo,
        issue_ref.number,
    )?;
    let comments = list_issue_comments(
        ctx,
        api,
        settings,
        &issue_ref.owner,
        &issue_ref.repo,
        issue_ref.number,
    );
    let viewer_login = github::get_viewer(ctx, api, &settings.personal_access_token)
        .map(|v| v.login)
        .unwrap_or_default();
    let now = now_ms();

    let results = build_issue_result(
        ctx,
        api,
        settings,
        &issue,
        "",
        0,
        &viewer_login,
        &query.trigger_keyword,
        &comments,
        false,
        now,
    )
    .into_iter()
    .collect();

    let mut resp = QueryResponse::from_results(results);
    resp.layout = QueryLayout::default().preview_width_ratio(0.0);
    Ok(resp)
}

fn query_issues(
    ctx: &Context,
    api: &WoxApi,
    query: &Query,
    parsed: &ParsedPluginQuery,
    settings: &PluginSettings,
) -> PluginResult<QueryResponse> {
    if let Some(issue_ref) = parsed.issue_ref.as_ref() {
        return query_issue_detail(ctx, api, query, issue_ref, settings);
    }

    let issue_data = get_my_issues(ctx, api, settings)?;
    let now = now_ms();

    let selected_state = query
        .refinements
        .get(REFINEMENT_ISSUE_STATE_ID)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("open");
    let selected_sort = query
        .refinements
        .get(REFINEMENT_ISSUE_SORT_ID)
        .map(|s| IssueSort::from_str(s))
        .unwrap_or(settings.issue_sort);

    let mut sections = issue_data.sections;
    if selected_state == "open" {
        sections.retain(|s| s.group != "Recently Closed");
    } else if selected_state == "closed" {
        sections.retain(|s| s.group == "Recently Closed");
    }

    if let Some(issue_group) = parsed.issue_group {
        let group_name = issue_group.group_name();
        let viewer_lower = issue_data.viewer_login.to_ascii_lowercase();
        sections = sections
            .into_iter()
            .filter(|s| s.group == group_name || s.group == "Recently Closed")
            .map(|mut s| {
                if s.group == "Recently Closed" {
                    s.issues.retain(|issue| {
                        if issue_group == IssueGroupFilter::Created {
                            issue
                                .user
                                .as_ref()
                                .map(|u| u.login.to_ascii_lowercase() == viewer_lower)
                                .unwrap_or(false)
                        } else {
                            get_issue_assignee_logins(issue)
                                .iter()
                                .any(|l| l.to_ascii_lowercase() == viewer_lower)
                        }
                    });
                }
                s
            })
            .filter(|s| !s.issues.is_empty())
            .collect();
    }

    if selected_sort != settings.issue_sort {
        for section in &mut sections {
            section
                .issues
                .sort_by(|a, b| compare_issues(a, b, selected_sort));
        }
    }

    let refinements = vec![
        QueryRefinement::single_select(
            REFINEMENT_ISSUE_STATE_ID,
            api.get_translation(ctx, "refinement_state_label"),
            vec![
                QueryRefinementOption::new("open", api.get_translation(ctx, "refinement_state_open")),
                QueryRefinementOption::new(
                    "closed",
                    api.get_translation(ctx, "refinement_state_closed"),
                ),
                QueryRefinementOption::new("all", api.get_translation(ctx, "refinement_state_all")),
            ],
        )
        .with_default_value(vec!["open".to_string()])
        .with_hotkey(primary_hotkey("s")),
        QueryRefinement::sort(
            REFINEMENT_ISSUE_SORT_ID,
            api.get_translation(ctx, "refinement_sort_label"),
            vec![
                QueryRefinementOption::new(
                    "updated-desc",
                    api.get_translation(ctx, "sort_updated_desc"),
                ),
                QueryRefinementOption::new(
                    "updated-asc",
                    api.get_translation(ctx, "sort_updated_asc"),
                ),
                QueryRefinementOption::new(
                    "created-desc",
                    api.get_translation(ctx, "sort_created_desc"),
                ),
                QueryRefinementOption::new(
                    "created-asc",
                    api.get_translation(ctx, "sort_created_asc"),
                ),
                QueryRefinementOption::new(
                    "comments-desc",
                    api.get_translation(ctx, "sort_comments_desc"),
                ),
                QueryRefinementOption::new(
                    "comments-asc",
                    api.get_translation(ctx, "sort_comments_asc"),
                ),
            ],
        )
        .with_default_value(vec![settings.issue_sort.as_str().to_string()])
        .with_hotkey(primary_hotkey("o")),
    ];

    let mut results = Vec::new();
    for section in &sections {
        let group_title = get_issue_group_title(ctx, api, &section.group);
        for (idx, issue) in section
            .issues
            .iter()
            .filter(|issue| matches_issue_search(issue, &parsed.search))
            .enumerate()
        {
            if let Some(mut res) = build_issue_result(
                ctx,
                api,
                settings,
                issue,
                &group_title,
                section.group_score,
                &issue_data.viewer_login,
                &query.trigger_keyword,
                &[],
                true,
                now,
            ) {
                res.score = 1000i64.saturating_sub(idx as i64);
                results.push(res);
            }
        }
    }

    if results.is_empty() {
        let subtitle = if parsed.search.trim().is_empty() {
            api.get_translation(ctx, "empty_issues_default")
        } else {
            tf(ctx, api, "empty_issues_with_search", &[&parsed.search])
        };
        results.push(empty_state_result(
            api.get_translation(ctx, "empty_issues_title"),
            subtitle,
            api.get_translation(ctx, "group_issues"),
            100,
            icon_github(),
        ));
    }

    let mut resp = QueryResponse::from_results(results).with_refinements(refinements);
    resp.layout = QueryLayout::default().preview_width_ratio(0.0);
    Ok(resp)
}

fn build_notification_result(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    n: &GitHubNotification,
    has_multiple_unread: bool,
    now: i64,
) -> QueryResult {
    let type_key = get_notification_type_translation_key(&n.subject.subject_type);
    let type_label = if type_key == "notification_type_default" {
        n.subject.subject_type.clone()
    } else {
        api.get_translation(ctx, type_key)
    };
    let reason_label = api.get_translation(ctx, get_notification_reason_translation_key(&n.reason));
    let updated_compact = format_compact_issue_date(&n.updated_at, now);
    let url = build_notification_url(n);
    let is_invitation = n.subject.subject_type == "RepositoryInvitation";
    let scope = n.id.clone();

    let mut tails = vec![
        QueryResultTail::text(n.repository.full_name.clone()),
        QueryResultTail::text(type_label.clone()),
        QueryResultTail::text(if n.unread {
            api.get_translation(ctx, "tail_unread")
        } else {
            api.get_translation(ctx, "tail_read")
        }),
    ];
    if !updated_compact.is_empty() {
        let mut age_tail = QueryResultTail::text(updated_compact);
        age_tail.tooltip = tf(ctx, api, "notification_updated_tooltip", &[&n.updated_at]);
        tails.push(age_tail);
    }

    let mut actions = Vec::new();
    if is_invitation {
        let tid = n.id.clone();
        let settings_acc = settings.clone();
        let notif_acc = n.clone();
        let toast = tf(
            ctx,
            api,
            "notify_accepted_invitation",
            &[&n.repository.full_name],
        );
        let mut accept_action = api.action_with_id(
            ctx,
            format!("{scope}:accept-invitation"),
            &api.get_translation(ctx, "action_accept_invitation"),
            move |ctx, api, _act| {
                if let Err(err) = accept_repository_invitation(ctx, api, &settings_acc, &notif_acc)
                {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                let _ = mark_notification_as_read(ctx, api, &settings_acc, &tid);
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(false));
            },
        );
        accept_action.icon = icon_action_accept();
        accept_action.is_default = true;
        accept_action.prevent_hide_after_action = true;
        actions.push(accept_action);
    }

    actions.push(open_url_action(
        ctx,
        api,
        &format!("{scope}:open-notification"),
        &api.get_translation(ctx, "action_open_in_browser"),
        url.clone(),
        !is_invitation,
        None,
    ));

    if n.unread {
        let tid = n.id.clone();
        let settings_read = settings.clone();
        let toast = api.get_translation(ctx, "notify_marked_notification_read");
        let mut mark_read = api.action_with_id(
            ctx,
            format!("{scope}:mark-read"),
            &api.get_translation(ctx, "action_mark_as_read"),
            move |ctx, api, _act| {
                if let Err(err) = mark_notification_as_read(ctx, api, &settings_read, &tid) {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(false));
            },
        );
        mark_read.icon = icon_action_mark_read();
        mark_read.hotkey = primary_hotkey("e");
        mark_read.prevent_hide_after_action = true;
        actions.push(mark_read);
    }

    let tid_done = n.id.clone();
    let settings_done = settings.clone();
    let toast_done = api.get_translation(ctx, "notify_marked_notification_done");
    let mut done_action = api.action_with_id(
        ctx,
        format!("{scope}:mark-done"),
        &api.get_translation(ctx, "action_mark_as_done"),
        move |ctx, api, _act| {
            if let Err(err) = mark_notification_as_done(ctx, api, &settings_done, &tid_done) {
                api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                return;
            }
            api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_done.clone()));
            api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(false));
        },
    );
    done_action.icon = icon_action_done();
    done_action.hotkey = primary_hotkey("d");
    done_action.prevent_hide_after_action = true;
    actions.push(done_action);

    let tid_unsub = n.id.clone();
    let settings_unsub = settings.clone();
    let toast_unsub = api.get_translation(ctx, "notify_unsubscribed_notification");
    let mut unsub_action = api.action_with_id(
        ctx,
        format!("{scope}:unsubscribe"),
        &api.get_translation(ctx, "action_unsubscribe"),
        move |ctx, api, _act| {
            if let Err(err) = unsubscribe_from_notification(ctx, api, &settings_unsub, &tid_unsub)
            {
                api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                return;
            }
            api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_unsub.clone()));
            api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(false));
        },
    );
    unsub_action.icon = icon_action_unsubscribe();
    unsub_action.hotkey = primary_hotkey("u");
    unsub_action.prevent_hide_after_action = true;
    actions.push(unsub_action);

    actions.push(copy_action(
        ctx,
        api,
        &format!("{scope}:copy-notification-url"),
        &api.get_translation(ctx, "action_copy_target_url"),
        url.clone(),
        api.get_translation(ctx, "notify_copied_notification_url"),
        Some(&primary_hotkey("c")),
    ));

    if has_multiple_unread {
        let settings_all = settings.clone();
        let toast_all = api.get_translation(ctx, "notify_marked_all_notifications_read");
        let mut mark_all = api.action_with_id(
            ctx,
            format!("{scope}:mark-all-read"),
            &api.get_translation(ctx, "action_mark_all_as_read"),
            move |ctx, api, _act| {
                if let Err(err) = mark_all_notifications_as_read(ctx, api, &settings_all) {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_all.clone()));
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(false));
            },
        );
        mark_all.icon = icon_action_mark_read();
        mark_all.hotkey = primary_hotkey("shift+a");
        mark_all.prevent_hide_after_action = true;
        actions.push(mark_all);
    }

    let mut preview = WoxPreview::default();
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_repository"),
        n.repository.full_name.clone(),
    );
    preview
        .preview_properties
        .insert(api.get_translation(ctx, "preview_type"), type_label.clone());
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_reason"),
        reason_label.clone(),
    );
    preview.preview_properties.insert(
        api.get_translation(ctx, "preview_unread"),
        api.get_translation(ctx, if n.unread { "common_yes" } else { "common_no" }),
    );
    preview
        .preview_properties
        .insert(api.get_translation(ctx, "preview_updated"), n.updated_at.clone());
    preview
        .preview_properties
        .insert(api.get_translation(ctx, "preview_target"), url);

    let restore_data = HashMap::from([
        ("kind".to_string(), "notification".to_string()),
        ("threadId".to_string(), n.id.clone()),
    ]);

    let mut res = QueryResult::new(n.subject.title.clone());
    res.id = format!("notification:{}", n.id);
    res.identity_key = format!("github:notification:{}", n.id);
    res.restore = Some(
        QueryResultRestore::new()
            .with_data(restore_data)
            .with_dynamic(true),
    );
    res.sub_title = format!("{} · {type_label} · {reason_label}", n.repository.full_name);
    res.icon = get_notification_icon(n);
    res.group = if n.unread {
        api.get_translation(ctx, "group_unread")
    } else {
        api.get_translation(ctx, "group_read")
    };
    res.group_score = if n.unread { 200 } else { 100 };
    res.tails = tails;
    res.preview = preview;
    res.actions = actions;
    res
}

fn query_notifications(
    ctx: &Context,
    api: &WoxApi,
    query: &Query,
    parsed: &ParsedPluginQuery,
    settings: &PluginSettings,
) -> PluginResult<QueryResponse> {
    let base_notifications: Vec<GitHubNotification> = list_notifications(ctx, api, settings)?
        .into_iter()
        .filter(|n| matches_notification_search(n, &parsed.search))
        .filter(|n| {
            if settings.repository_filter_mode == RepositoryFilterMode::All
                || settings.repository_list.is_empty()
            {
                return true;
            }
            let repo = n.repository.full_name.to_ascii_lowercase();
            let listed = settings.repository_list.contains(&repo);
            match settings.repository_filter_mode {
                RepositoryFilterMode::Include => listed,
                RepositoryFilterMode::Exclude => !listed,
                RepositoryFilterMode::All => true,
            }
        })
        .collect();

    let show_unread_only = parsed.unread_only
        || query
            .refinements
            .get(REFINEMENT_UNREAD_ID)
            .map(|s| s.trim() == "unread")
            .unwrap_or(false);
    let selected_types = parse_multi_select(query.refinements.get(REFINEMENT_TYPE_ID));
    let selected_repos = parse_multi_select(query.refinements.get(REFINEMENT_REPO_ID));

    let mut type_counts: HashMap<&str, i64> = HashMap::new();
    let mut repo_counts: HashMap<&str, i64> = HashMap::new();
    for n in &base_notifications {
        *type_counts.entry(n.subject.subject_type.as_str()).or_default() += 1;
        *repo_counts.entry(n.repository.full_name.as_str()).or_default() += 1;
    }

    let mut refinements = vec![QueryRefinement::toggle(
        REFINEMENT_UNREAD_ID,
        api.get_translation(ctx, "refinement_unread_label"),
        vec![QueryRefinementOption::new(
            "unread",
            api.get_translation(ctx, "refinement_unread_only"),
        )],
    )
    .with_hotkey(primary_hotkey("u"))];

    if type_counts.len() > 1 {
        let mut types: Vec<(&str, i64)> = type_counts.into_iter().collect();
        types.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let options = types
            .into_iter()
            .map(|(ty, count)| {
                let key = get_notification_type_translation_key(ty);
                let label = if key == "notification_type_default" {
                    ty.to_string()
                } else {
                    api.get_translation(ctx, key)
                };
                QueryRefinementOption::new(ty, label).with_count(count)
            })
            .collect();
        refinements.push(
            QueryRefinement::multi_select(
                REFINEMENT_TYPE_ID,
                api.get_translation(ctx, "refinement_type_label"),
                options,
            )
            .with_hotkey(primary_hotkey("t")),
        );
    }

    if repo_counts.len() > 1 {
        let mut repos: Vec<(&str, i64)> = repo_counts.into_iter().collect();
        repos.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let options = repos
            .into_iter()
            .map(|(repo, count)| QueryRefinementOption::new(repo, repo).with_count(count))
            .collect();
        refinements.push(
            QueryRefinement::multi_select(
                REFINEMENT_REPO_ID,
                api.get_translation(ctx, "refinement_repo_label"),
                options,
            )
            .with_hotkey(primary_hotkey("r")),
        );
    }

    let filtered: Vec<&GitHubNotification> = base_notifications
        .iter()
        .filter(|n| !show_unread_only || n.unread)
        .filter(|n| selected_types.is_empty() || selected_types.contains(&n.subject.subject_type))
        .filter(|n| selected_repos.is_empty() || selected_repos.contains(&n.repository.full_name))
        .collect();

    let unread_count = filtered.iter().filter(|n| n.unread).count();
    let now = now_ms();
    let mut results: Vec<QueryResult> = filtered
        .iter()
        .enumerate()
        .map(|(idx, n)| {
            let mut res = build_notification_result(ctx, api, settings, n, unread_count > 1, now);
            res.score = 1000i64.saturating_sub(idx as i64);
            res
        })
        .collect();

    if results.is_empty() {
        let subtitle = if parsed.search.trim().is_empty() {
            api.get_translation(ctx, "empty_notifications_default")
        } else {
            tf(
                ctx,
                api,
                "empty_notifications_with_search",
                &[&parsed.search],
            )
        };
        results.push(empty_state_result(
            api.get_translation(ctx, "empty_notifications_title"),
            subtitle,
            api.get_translation(ctx, "group_notifications"),
            100,
            icon_github(),
        ));
    }

    Ok(QueryResponse::from_results(results).with_refinements(refinements))
}

fn build_repo_icon(repo: &GitHubRepository) -> WoxImage {
    repo.owner
        .as_ref()
        .map(|o| o.avatar_url.as_str())
        .filter(|u| !u.trim().is_empty())
        .map(|u| WoxImage::url(get_sized_avatar_url(u, 64)))
        .unwrap_or_else(icon_repository_tag)
}

fn build_starred_repo_result(
    ctx: &Context,
    api: &WoxApi,
    repo: &GitHubRepository,
    group: Option<&str>,
    now: i64,
) -> QueryResult {
    let mut tails = Vec::new();
    if let Some(lang) = repo.language.as_deref() {
        if !lang.trim().is_empty() {
            tails.push(QueryResultTail::text(lang));
        }
    }
    let mut star_tail = QueryResultTail::text(repo.stargazers_count.to_string());
    star_tail.tooltip = tf(
        ctx,
        api,
        "repo_stars_tooltip",
        &[&repo.stargazers_count.to_string()],
    );
    tails.push(QueryResultTail::image(icon_star()));
    tails.push(star_tail);

    if let Some(starred_at) = repo.starred_at.as_deref() {
        let compact = format_compact_issue_date(starred_at, now);
        if !compact.is_empty() {
            let mut starred_tail = QueryResultTail::text(compact);
            starred_tail.tooltip = tf(ctx, api, "repo_starred_tooltip", &[starred_at]);
            tails.push(starred_tail);
        }
    }

    let description = repo
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_default();

    let scope = repo.id.to_string();
    let actions = vec![
        open_url_action(
            ctx,
            api,
            &format!("{scope}:open-repo"),
            &api.get_translation(ctx, "action_open_in_browser"),
            repo.html_url.clone(),
            true,
            None,
        ),
        copy_action(
            ctx,
            api,
            &format!("{scope}:copy-repo-url"),
            &api.get_translation(ctx, "action_copy_repo_url"),
            repo.html_url.clone(),
            api.get_translation(ctx, "notify_copied_repo_url"),
            Some(&primary_hotkey("c")),
        ),
    ];

    let restore_data = HashMap::from([
        ("kind".to_string(), "repo".to_string()),
        ("fullName".to_string(), repo.full_name.clone()),
    ]);

    let mut res = QueryResult::new(repo.full_name.clone());
    res.id = format!("repo:{}", repo.full_name);
    res.identity_key = format!("github:repo:{}", repo.full_name);
    res.restore = Some(QueryResultRestore::new().with_data(restore_data));
    res.sub_title = description;
    res.icon = build_repo_icon(repo);
    res.group = group.unwrap_or("").to_string();
    res.tails = tails;
    res.actions = actions;
    res
}

fn query_starred(
    ctx: &Context,
    api: &WoxApi,
    query: &Query,
    parsed: &ParsedPluginQuery,
    settings: &PluginSettings,
) -> PluginResult<QueryResponse> {
    let repos = list_starred_repos(ctx, api, settings)?;
    let now = now_ms();

    let selected_sort = query
        .refinements
        .get(REFINEMENT_STARRED_SORT_ID)
        .map(|s| StarredSort::from_str(s))
        .unwrap_or(StarredSort::StarredDesc);

    let refinements = vec![QueryRefinement::sort(
        REFINEMENT_STARRED_SORT_ID,
        api.get_translation(ctx, "refinement_sort_label"),
        vec![
            QueryRefinementOption::new(
                "starred-desc",
                api.get_translation(ctx, "sort_starred_desc"),
            ),
            QueryRefinementOption::new("stars-desc", api.get_translation(ctx, "sort_stars_desc")),
        ],
    )
    .with_default_value(vec!["starred-desc".to_string()])
    .with_hotkey(primary_hotkey("o"))];

    let mut filtered: Vec<GitHubRepository> = repos
        .into_iter()
        .filter(|repo| matches_repository_search(repo, &parsed.search))
        .collect();
    filtered.sort_by(|a, b| compare_starred_repos(a, b, selected_sort));

    let mut results: Vec<QueryResult> = filtered
        .into_iter()
        .enumerate()
        .map(|(idx, repo)| {
            let mut res = build_starred_repo_result(ctx, api, &repo, None, now);
            res.score = 1000i64.saturating_sub(idx as i64);
            res
        })
        .collect();

    if results.is_empty() {
        let subtitle = if parsed.search.trim().is_empty() {
            api.get_translation(ctx, "empty_starred_default")
        } else {
            tf(ctx, api, "empty_starred_with_search", &[&parsed.search])
        };
        let mut empty = QueryResult::new(api.get_translation(ctx, "empty_starred_title"));
        empty.sub_title = subtitle;
        empty.icon = icon_github();
        results.push(empty);
    }

    Ok(QueryResponse::from_results(results).with_refinements(refinements))
}

fn build_user_list_result(
    ctx: &Context,
    api: &WoxApi,
    list: &GitHubUserList,
    viewer_login: &str,
    trigger_keyword: &str,
) -> QueryResult {
    let url = user_list_url(viewer_login, list);
    let detail_query = build_list_detail_query(trigger_keyword, &list.name);
    let scope = list.id.clone();

    let mut open_list = api.action_with_id(
        ctx,
        format!("{scope}:browse-list"),
        &api.get_translation(ctx, "action_browse_list"),
        move |ctx, api, _act| {
            api.change_query(ctx, detail_query.clone());
        },
    );
    open_list.icon = icon_list();
    open_list.is_default = true;
    open_list.prevent_hide_after_action = true;

    let mut actions = vec![open_list];
    if !url.is_empty() {
        actions.push(open_url_action(
            ctx,
            api,
            &format!("{scope}:open-list"),
            &api.get_translation(ctx, "action_open_in_browser"),
            url,
            false,
            None,
        ));
    }

    let description = list
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            tf(
                ctx,
                api,
                "list_default_subtitle",
                &[&list.items_count.to_string()],
            )
        });

    let mut count_tail = QueryResultTail::text(list.items_count.to_string());
    count_tail.tooltip = tf(
        ctx,
        api,
        "list_repos_tooltip",
        &[&list.items_count.to_string()],
    );
    let mut tails = vec![count_tail];
    if list.is_private {
        tails.push(QueryResultTail::text(
            api.get_translation(ctx, "list_private_label"),
        ));
    }

    let restore_data = HashMap::from([
        ("kind".to_string(), "list".to_string()),
        ("listId".to_string(), list.id.clone()),
        ("trigger".to_string(), trigger_keyword.to_string()),
    ]);

    let mut res = QueryResult::new(list.name.clone());
    res.id = format!("list:{}", list.id);
    res.identity_key = format!("github:list:{}", list.id);
    res.restore = Some(QueryResultRestore::new().with_data(restore_data));
    res.sub_title = description;
    res.icon = icon_list();
    res.score = list.items_count;
    res.tails = tails;
    res.actions = actions;
    res
}

fn query_lists(
    ctx: &Context,
    api: &WoxApi,
    query: &Query,
    parsed: &ParsedPluginQuery,
    settings: &PluginSettings,
) -> PluginResult<QueryResponse> {
    let star_lists = list_user_lists(ctx, api, settings)?;
    let list_match = resolve_user_list_query(
        &star_lists.lists,
        &parsed.search,
        parsed.list_name.as_deref(),
    );

    if let Some(list) = list_match.list {
        let items = list_user_list_items(ctx, api, settings, &list.id)?;
        let now = now_ms();
        let sort_value = query
            .refinements
            .get(REFINEMENT_LIST_SORT_ID)
            .map(|s| ListItemSort::from_str(s))
            .unwrap_or(ListItemSort::ListOrder);

        let refinements = vec![QueryRefinement::sort(
            REFINEMENT_LIST_SORT_ID,
            api.get_translation(ctx, "refinement_sort_label"),
            vec![
                QueryRefinementOption::new("list-order", api.get_translation(ctx, "sort_list_order")),
                QueryRefinementOption::new("stars-desc", api.get_translation(ctx, "sort_stars_desc")),
            ],
        )
        .with_default_value(vec!["list-order".to_string()])
        .with_hotkey(primary_hotkey("o"))];

        let mut filtered: Vec<GitHubRepository> = items
            .into_iter()
            .filter(|repo| matches_repository_search(repo, &list_match.repo_search))
            .collect();
        if sort_value == ListItemSort::StarsDesc {
            filtered.sort_by(|a, b| compare_starred_repos(a, b, StarredSort::StarsDesc));
        }

        let mut results: Vec<QueryResult> = filtered
            .into_iter()
            .enumerate()
            .map(|(idx, repo)| {
                let mut res = build_starred_repo_result(ctx, api, &repo, None, now);
                res.score = if sort_value == ListItemSort::StarsDesc {
                    repo.stargazers_count
                } else {
                    10000i64.saturating_sub(idx as i64)
                };
                res
            })
            .collect();

        if results.is_empty() {
            let subtitle = if list_match.repo_search.trim().is_empty() {
                tf(ctx, api, "empty_list_items_default", &[&list.name])
            } else {
                tf(
                    ctx,
                    api,
                    "empty_list_items_with_search",
                    &[&list_match.repo_search],
                )
            };
            let mut empty = QueryResult::new(api.get_translation(ctx, "empty_list_items_title"));
            empty.sub_title = subtitle;
            empty.icon = icon_list();
            results.push(empty);
        }

        return Ok(QueryResponse::from_results(results).with_refinements(refinements));
    }

    let mut filtered_lists: Vec<&GitHubUserList> = star_lists
        .lists
        .iter()
        .filter(|list| matches_user_list_search(list, &list_match.list_search))
        .collect();
    filtered_lists.sort_by(|a, b| b.items_count.cmp(&a.items_count));

    let mut results: Vec<QueryResult> = filtered_lists
        .into_iter()
        .map(|list| {
            build_user_list_result(
                ctx,
                api,
                list,
                &star_lists.viewer_login,
                &query.trigger_keyword,
            )
        })
        .collect();

    if results.is_empty() {
        let subtitle = if parsed.search.trim().is_empty() {
            api.get_translation(ctx, "empty_lists_default")
        } else {
            tf(ctx, api, "empty_lists_with_search", &[&parsed.search])
        };
        let mut empty = QueryResult::new(api.get_translation(ctx, "empty_lists_title"));
        empty.sub_title = subtitle;
        empty.icon = icon_list();
        results.push(empty);
    }

    Ok(QueryResponse::from_results(results))
}

fn poll_in_background(ctx: &Context, api: &WoxApi) {
    {
        let Ok(mut in_flight) = poll_lock().lock() else {
            return;
        };
        if *in_flight {
            return;
        }
        *in_flight = true;
    }

    let settings = get_settings(ctx, api);
    if !settings.personal_access_token.trim().is_empty() {
        match list_notifications(ctx, api, &settings) {
            Ok(notifications) => {
                let unread_count = notifications.iter().filter(|n| n.unread).count();
                if unread_count > 0 {
                    let title = tf(
                        ctx,
                        api,
                        "attention_unread_notifications",
                        &[&unread_count.to_string()],
                    );
                    let req = PushAttentionRequest::new("notifications-unread", &title)
                        .with_icon(icon_github())
                        .with_action(AttentionAction::change_query("gh notifications "));
                    let _ = api.push_attention(ctx, req);
                }
            }
            Err(err) => {
                api.log(ctx, LogLevel::Error, format!("Background poll failed: {err}"));
            }
        }
        sync_starred_if_stale(ctx, api, &settings);
    }

    if let Ok(mut in_flight) = poll_lock().lock() {
        *in_flight = false;
    }
}

impl WoxPlugin for GithubPlugin {
    fn get_widget_snapshots(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        option: wox_plugin::GetWidgetSnapshotsOption,
    ) -> PluginResult<wox_plugin::GetWidgetSnapshotsResult> {
        widget::snapshots(ctx, api, option)
    }

    fn run_widget_action(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        option: wox_plugin::RunWidgetActionOption,
    ) -> PluginResult<wox_plugin::RunWidgetActionResult> {
        widget::widget_action(ctx, api, option)
    }

    fn init(&mut self, ctx: &Context, api: &WoxApi, _params: InitParams) -> PluginResult<()> {
        init_github_caches(ctx, api);
        api.on_setting_changed(ctx, |ctx, api, key, _value| {
            if matches!(
                key.as_str(),
                "personalAccessToken"
                    | "numberOfResults"
                    | "issueSort"
                    | "showCreated"
                    | "showAssigned"
                    | "showMentioned"
                    | "showRecentlyClosed"
                    | "repositoryFilterMode"
                    | "repositoryList"
            ) {
                invalidate_issue_caches();
                invalidate_notification_caches(ctx, api);
            }
            if key == "personalAccessToken" {
                invalidate_starred_caches(ctx, api);
                invalidate_user_list_caches(ctx, api);
            }
            api.log(
                ctx,
                LogLevel::Info,
                "GitHub plugin settings changed, caches invalidated",
            );
        });
        api.on_unload(ctx, |_ctx, _api| {});
        api.log(ctx, LogLevel::Info, "GitHub plugin initialized");
        Ok(())
    }

    fn query(&mut self, ctx: &Context, api: &WoxApi, query: Query) -> PluginResult<QueryResponse> {
        let settings = get_settings(ctx, api);
        let parsed = parse_plugin_query(&query.command, &query.search, query.query_hint.as_ref());

        if settings.personal_access_token.trim().is_empty() {
            let mut results = setup_results(ctx, api, &query);
            results.extend(build_home_results(ctx, api, &query, &parsed.search));
            return Ok(QueryResponse::from_results(results));
        }

        let res = match parsed.mode {
            QueryMode::Home => Ok(QueryResponse::from_results(build_home_results(
                ctx,
                api,
                &query,
                &parsed.search,
            ))),
            QueryMode::Issues => query_issues(ctx, api, &query, &parsed, &settings),
            QueryMode::Notifications => query_notifications(ctx, api, &query, &parsed, &settings),
            QueryMode::Starred => query_starred(ctx, api, &query, &parsed, &settings),
            QueryMode::Lists => query_lists(ctx, api, &query, &parsed, &settings),
        };

        match res {
            Ok(resp) => Ok(resp),
            Err(err) => {
                let msg = err.to_string();
                api.log(ctx, LogLevel::Error, &msg);
                Ok(QueryResponse::from_results(vec![empty_state_result(
                    api.get_translation(ctx, "error_request_failed_title"),
                    msg,
                    api.get_translation(ctx, "group_errors"),
                    500,
                    icon_github(),
                )]))
            }
        }
    }

    fn on_scheduled(&mut self, ctx: &Context, api: &WoxApi, handler: &str) -> PluginResult<()> {
        if handler == "poll_notifications" {
            poll_in_background(ctx, api);
        }
        Ok(())
    }

    fn on_manifest_tool(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        handler: &str,
        option: InvokePluginToolHandlerOption,
    ) -> InvokePluginToolHandlerResult {
        tools::handle_manifest_tool(ctx, api, handler, option)
    }

    fn restore_query_result(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        request: RestoreQueryResultRequest,
    ) -> PluginResult<Option<QueryResult>> {
        let kind = request
            .data
            .get("kind")
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if request.identity_key.starts_with("github:home:") {
                    Some("home")
                } else if request.identity_key.starts_with("github:issue:") {
                    Some("issue")
                } else if request.identity_key.starts_with("github:notification:") {
                    Some("notification")
                } else if request.identity_key.starts_with("github:repo:") {
                    Some("repo")
                } else if request.identity_key.starts_with("github:list:") {
                    Some("list")
                } else {
                    None
                }
            })
            .unwrap_or("");

        if kind == "home" {
            let cmd = request
                .data
                .get("command")
                .map(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| request.identity_key.strip_prefix("github:home:"))
                .unwrap_or("");
            let trigger = request
                .data
                .get("trigger")
                .map(|s| s.as_str())
                .unwrap_or("gh");
            return Ok(build_home_entry_result(ctx, api, trigger, cmd));
        }

        let settings = get_settings(ctx, api);
        if settings.personal_access_token.trim().is_empty() {
            return Err("GitHub personal access token is not configured".to_string());
        }

        match kind {
            "issue" => {
                let (repo_from_key, num_from_key) = request
                    .identity_key
                    .strip_prefix("github:issue:")
                    .and_then(|rest| rest.split_once('#'))
                    .unwrap_or(("", ""));
                let repo_full_name = request
                    .data
                    .get("repo")
                    .map(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(repo_from_key);
                let number_str = request
                    .data
                    .get("number")
                    .map(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(num_from_key);
                let Some((owner, repo)) = repo_full_name.split_once('/') else {
                    return Ok(None);
                };
                let Ok(number) = number_str.parse::<i64>() else {
                    return Ok(None);
                };
                let Some(issue) = get_issue_by_ref_optional(
                    ctx,
                    api,
                    &settings,
                    owner,
                    repo,
                    number,
                )?
                else {
                    return Ok(None);
                };

                let detail = request
                    .data
                    .get("detail")
                    .is_some_and(|v| v == "true");
                let comments = if detail {
                    list_issue_comments(ctx, api, &settings, owner, repo, number)
                } else {
                    Vec::new()
                };
                let viewer_login = github::get_viewer(ctx, api, &settings.personal_access_token)
                    .map(|v| v.login)
                    .unwrap_or_default();
                let trigger = request
                    .data
                    .get("trigger")
                    .map(|s| s.as_str())
                    .unwrap_or("gh");
                Ok(build_issue_result(
                    ctx,
                    api,
                    &settings,
                    &issue,
                    "",
                    0,
                    &viewer_login,
                    trigger,
                    &comments,
                    !detail,
                    now_ms(),
                ))
            }
            "notification" => {
                let thread_id = request
                    .data
                    .get("threadId")
                    .map(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| request.identity_key.strip_prefix("github:notification:"))
                    .unwrap_or("");
                if thread_id.is_empty() {
                    return Ok(None);
                }
                let Some(n) =
                    get_notification_thread_optional(ctx, api, &settings, thread_id)?
                else {
                    return Ok(None);
                };
                let mut res =
                    build_notification_result(ctx, api, &settings, &n, false, now_ms());
                res.group.clear();
                res.group_score = 0;
                Ok(Some(res))
            }
            "repo" => {
                let full_name = request
                    .data
                    .get("fullName")
                    .map(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| request.identity_key.strip_prefix("github:repo:"))
                    .unwrap_or("");
                if !full_name.contains('/') {
                    return Ok(None);
                }
                let Some(repo) = get_repository_optional(ctx, api, &settings, full_name)? else {
                    return Ok(None);
                };
                Ok(Some(build_starred_repo_result(
                    ctx,
                    api,
                    &repo,
                    None,
                    now_ms(),
                )))
            }
            "list" => {
                let list_id = request
                    .data
                    .get("listId")
                    .map(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| request.identity_key.strip_prefix("github:list:"))
                    .unwrap_or("");
                if list_id.is_empty() {
                    return Ok(None);
                }
                let star_lists = list_user_lists(ctx, api, &settings)?;
                let Some(list) = star_lists.lists.iter().find(|l| l.id == list_id) else {
                    return Ok(None);
                };
                let trigger = request
                    .data
                    .get("trigger")
                    .map(|s| s.as_str())
                    .unwrap_or("gh");
                Ok(Some(build_user_list_result(
                    ctx,
                    api,
                    list,
                    &star_lists.viewer_login,
                    trigger,
                )))
            }
            _ => Ok(None),
        }
    }
}

export_wox_plugin!(GithubPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_icon_handles_not_planned() {
        let issue = GitHubIssue {
            id: 1,
            number: 1,
            title: "t".to_string(),
            body: None,
            state: "closed".to_string(),
            state_reason: Some("not_planned".to_string()),
            html_url: "https://github.com/o/r/issues/1".to_string(),
            repository_url: "https://api.github.com/repos/o/r".to_string(),
            comments: 0,
            created_at: "2025-01-01T00:00:00Z".to_string(),
            updated_at: "2025-01-01T00:00:00Z".to_string(),
            user: None,
            assignees: vec![],
            labels: vec![],
            pull_request: None,
        };
        assert_eq!(
            get_issue_icon(&issue).image_data,
            icon_issue_not_planned().image_data
        );
    }
}
