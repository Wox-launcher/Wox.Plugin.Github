mod format;
mod github;
mod icons;
mod issue_view;
mod query;
mod settings;
mod tools;
mod types;
mod widget;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde_json::json;
use wox_plugin::{
    export_wox_plugin, AttentionAction, Context, CopyParams, FormActionContext, InitParams,
    InvokePluginToolHandlerOption, InvokePluginToolHandlerResult, LogLevel, OpenUrlOption,
    PlainQuery, PluginResult, PushAttentionRequest, Query, QueryLayout, QueryRefinement,
    QueryRefinementOption, QueryResponse, QueryResult, QueryResultAction, QueryResultRestore,
    QueryResultTail, RefreshQueryParam, RestoreQueryResultRequest, ShowToastMsgOption, WoxApi,
    WoxImage, WoxPlugin, WoxPreview, WoxPreviewTag,
};

use crate::format::{
    build_notification_url, format_compact_issue_date, format_readable_utc,
    get_notification_reason_translation_key, get_notification_type_translation_key,
    get_sized_avatar_url, now_ms,
};
use crate::github::{
    accept_repository_invitation, assign_issue_to_viewer, close_issue, compare_issues,
    compare_starred_repos, compare_user_repos, create_issue_comment, get_issue_assignee_logins,
    get_issue_by_ref, get_issue_by_ref_optional, get_issue_repository_full_name,
    get_my_issues_streaming, get_notification_thread_optional, get_repository_optional,
    get_subject_state,
    init_github_caches, invalidate_issue_caches, invalidate_notification_caches,
    invalidate_starred_caches, invalidate_user_list_caches, invalidate_user_repos_caches,
    is_starred_fully_synced, list_issue_comments, list_notifications, list_starred_repos,
    list_user_list_items, list_user_lists, list_user_repos, mark_all_notifications_as_read,
    mark_notification_as_done, mark_notification_as_read, matches_issue_search,
    matches_notification_search, matches_repository_search, refresh_starred_repos_cache,
    refresh_user_repos_cache, reopen_issue, sync_starred_if_stale, sync_user_repos_if_stale,
    unassign_issue_from_viewer, unsubscribe_from_notification,
};
use crate::icons::{
    icon_action_accept, icon_action_assign, icon_action_close, icon_action_copy, icon_action_done,
    icon_action_mark_read, icon_action_open_external, icon_action_refresh, icon_action_reopen,
    icon_action_skip, icon_action_unassign, icon_action_unsubscribe, icon_comment, icon_github,
    icon_issue_closed, icon_issue_not_planned, icon_issue_open, icon_list,
    icon_notification_inbox_colored, icon_pull_request_closed, icon_pull_request_merged,
    icon_pull_request_open, icon_repo, icon_repository_tag, icon_star,
};
use crate::query::{
    build_issue_detail_query, build_list_detail_query, matches_user_list_search,
    parse_plugin_query, resolve_user_list_query, user_list_url,
};
use crate::settings::get_settings;
use crate::types::{
    GitHubIssue, GitHubNotification, GitHubRepository, GitHubUserList, IssueGroupFilter, IssueRef,
    IssueSection, IssueSort, ListItemSort, ParsedPluginQuery, PluginSettings, QueryMode, RepoSort,
    RepoVisibility, RepositoryFilterMode, StarredSort,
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
const REFINEMENT_REPO_VISIBILITY_ID: &str = "repo_visibility";
const REFINEMENT_REPO_SORT_ID: &str = "repo_sort";

#[derive(Default)]
pub struct GithubPlugin;

static POLL_IN_FLIGHT: OnceLock<Mutex<bool>> = OnceLock::new();

fn poll_lock() -> &'static Mutex<bool> {
    POLL_IN_FLIGHT.get_or_init(|| Mutex::new(false))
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
    icon: WoxImage,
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
    action.icon = icon;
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

fn refresh_action<F>(ctx: &Context, api: &WoxApi, id: &str, on_refresh: F) -> QueryResultAction
where
    F: Fn(&Context, &WoxApi) -> Result<(), String> + Send + Sync + 'static,
{
    let toast_ok = api.get_translation(ctx, "notify_refreshed");
    let mut action = api.action_with_id(
        ctx,
        id,
        &api.get_translation(ctx, "action_refresh"),
        move |ctx, api, _act| {
            if let Err(err) = on_refresh(ctx, api) {
                api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                return;
            }
            api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_ok.clone()));
            api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(true));
        },
    );
    action.icon = icon_action_refresh();
    action.hotkey = primary_hotkey("shift+r");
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
            icon_action_copy(),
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
            icons::icon_action_issue(),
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
            icons::icon_action_issue(),
        ),
        "notifications" => (
            "home-notifications",
            api.get_translation(ctx, "home_notifications_title"),
            api.get_translation(ctx, "home_notifications_subtitle"),
            icon_notification_inbox_colored(),
            api.get_translation(ctx, "action_open_notifications"),
            icons::icon_action_inbox(),
        ),
        "starred" => (
            "home-starred",
            api.get_translation(ctx, "home_starred_title"),
            api.get_translation(ctx, "home_starred_subtitle"),
            icon_star(),
            api.get_translation(ctx, "action_open_starred"),
            icons::icon_action_star(),
        ),
        "lists" => (
            "home-lists",
            api.get_translation(ctx, "home_lists_title"),
            api.get_translation(ctx, "home_lists_subtitle"),
            icon_list(),
            api.get_translation(ctx, "action_open_lists"),
            icons::icon_action_list(),
        ),
        "repos" => (
            "home-repos",
            api.get_translation(ctx, "home_repos_title"),
            api.get_translation(ctx, "home_repos_subtitle"),
            icon_repo(),
            api.get_translation(ctx, "action_open_repos"),
            icons::icon_action_repo(),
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
    for cmd in ["issues", "notifications", "starred", "lists", "repos"] {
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

fn make_issue_view_strings(ctx: &Context, api: &WoxApi) -> issue_view::IssueViewStrings {
    issue_view::IssueViewStrings {
        unknown_author: api.get_translation(ctx, "issue_unknown_author"),
        no_description: api.get_translation(ctx, "issue_no_description"),
        opened_ago_template: api.get_translation(ctx, "issue_opened_ago"),
        commented_ago_template: api.get_translation(ctx, "issue_commented_ago"),
        state_open: api.get_translation(ctx, "issue_state_open"),
        state_closed: api.get_translation(ctx, "issue_state_closed"),
        state_closed_completed: api.get_translation(ctx, "issue_state_closed_completed"),
        state_closed_not_planned: api.get_translation(ctx, "issue_state_closed_not_planned"),
        preview_state: api.get_translation(ctx, "preview_state"),
        preview_repository: api.get_translation(ctx, "preview_repository"),
        preview_comments: api.get_translation(ctx, "preview_comments"),
        preview_updated: api.get_translation(ctx, "preview_updated"),
        preview_updated_template: api.get_translation(ctx, "preview_updated_value"),
        preview_author: api.get_translation(ctx, "preview_author"),
        preview_assignees: api.get_translation(ctx, "preview_assignees"),
        preview_assigned_template: api.get_translation(ctx, "preview_assigned_value"),
        preview_labels: api.get_translation(ctx, "preview_labels"),
        comment_single: api.get_translation(ctx, "issue_comment_single"),
        comments_plural_template: api.get_translation(ctx, "issue_comments_tail"),
        reply_tab_write: api.get_translation(ctx, "reply_tab_write"),
        reply_tab_preview: api.get_translation(ctx, "reply_tab_preview"),
        reply_preview_empty: api.get_translation(ctx, "reply_preview_empty"),
        reply_placeholder: api.get_translation(ctx, "reply_placeholder"),
        reply_hint: api.get_translation(ctx, "reply_hint"),
        reply_mention_label: api.get_translation(ctx, "reply_mention_label"),
        reply_submit_button: api.get_translation(ctx, "reply_submit_button"),
        reply_close_button: api.get_translation(ctx, "reply_close_button"),
        reply_close_with_comment_button: api.get_translation(ctx, "reply_close_with_comment_button"),
        reply_submitting_button: api.get_translation(ctx, "reply_submitting_button"),
        notify_reply_empty: api.get_translation(ctx, "notify_reply_empty"),
        notify_replied_template: api.get_translation(ctx, "notify_replied_issue"),
        notify_replied_and_closed_template: api.get_translation(ctx, "notify_replied_and_closed_issue"),
        notify_closed_template: api.get_translation(ctx, "notify_closed_issue_completed"),
    }
}

fn build_issue_preview(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
    repo_full_name: &str,
    viewer_login: &str,
    viewer_avatar_url: Option<&str>,
    comments: &[crate::types::GitHubIssueComment],
    include_reply_box: bool,
    now: i64,
) -> WoxPreview {
    let strings = make_issue_view_strings(ctx, api);
    issue_view::build_issue_preview(
        ctx,
        api,
        settings,
        issue,
        repo_full_name,
        viewer_login,
        viewer_avatar_url,
        comments,
        include_reply_box,
        strings,
        now,
    )
}

fn build_issue_actions(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
    repo_full_name: &str,
    viewer_login: &str,
    trigger_keyword: &str,
    comments: &[crate::types::GitHubIssueComment],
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
        view_issue.icon = icons::icon_action_comment();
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

    let is_closed = issue.state.eq_ignore_ascii_case("closed");
    if let Some((owner, repo)) = repo_full_name.split_once('/') {
        let owner_s = owner.to_string();
        let repo_s = repo.to_string();
        let settings_reply = settings.clone();
        let issue_reply = issue.clone();
        let empty_msg = api.get_translation(ctx, "notify_reply_empty");
        let toast_replied = tf(
            ctx,
            api,
            "notify_replied_issue",
            &[&issue.number.to_string()],
        );
        let toast_replied_closed = tf(
            ctx,
            api,
            "notify_replied_and_closed_issue",
            &[&issue.number.to_string()],
        );

        let mention_list =
            issue_view::collect_issue_mention_candidates(issue, comments, viewer_login);
        let body_tooltip = if mention_list.is_empty() {
            api.get_translation(ctx, "form_reply_body_tooltip")
        } else {
            let joined = mention_list
                .iter()
                .take(8)
                .map(|m| format!("@{m}"))
                .collect::<Vec<_>>()
                .join(" ");
            tf(ctx, api, "form_reply_body_tooltip_with_mentions", &[&joined])
        };

        let mut reply_form = vec![json!({
            "Type": "textbox",
            "Value": {
                "Key": "body",
                "Label": api.get_translation(ctx, "form_reply_body_label"),
                "Tooltip": body_tooltip,
                "DefaultValue": "",
                "MaxLines": 8,
                "Style": { "Width": 460 }
            }
        })];
        if !is_closed {
            reply_form.push(json!({
                "Type": "checkbox",
                "Value": {
                    "Key": "close_issue",
                    "Label": api.get_translation(ctx, "form_reply_close_label"),
                    "DefaultValue": "false",
                    "Style": {}
                }
            }));
        }

        let mut reply_action = api.form_action_with_id(
            ctx,
            format!("{scope}:reply-issue"),
            &api.get_translation(ctx, "action_reply_issue"),
            move |ctx, api, act: FormActionContext| {
                let body = act
                    .values
                    .get("body")
                    .map(|s| s.trim())
                    .unwrap_or_default();
                if body.is_empty() {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(empty_msg.clone()));
                    return;
                }
                if let Err(err) = create_issue_comment(
                    ctx,
                    api,
                    &settings_reply,
                    &owner_s,
                    &repo_s,
                    issue_reply.number,
                    body,
                ) {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                    return;
                }
                let should_close = act
                    .values
                    .get("close_issue")
                    .is_some_and(|v| v.trim() == "true");
                if should_close {
                    if let Err(err) =
                        close_issue(ctx, api, &settings_reply, &issue_reply, "completed")
                    {
                        api.show_toast_msg(ctx, ShowToastMsgOption::new(err));
                        api.refresh_query(
                            ctx,
                            RefreshQueryParam::default().preserve_selected_index(true),
                        );
                        return;
                    }
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_replied_closed.clone()));
                } else {
                    api.show_toast_msg(ctx, ShowToastMsgOption::new(toast_replied.clone()));
                }
                api.refresh_query(ctx, RefreshQueryParam::default().preserve_selected_index(true));
            },
        );
        reply_action.icon = icons::icon_action_reply();
        reply_action.hotkey = primary_hotkey("e");
        reply_action.prevent_hide_after_action = true;
        reply_action.form = reply_form;
        actions.push(reply_action);
    }

    actions.push(copy_action(
        ctx,
        api,
        icons::icon_action_copy_url(),
        &format!("{scope}:copy-issue-url"),
        &api.get_translation(ctx, "action_copy_issue_url"),
        issue.html_url.clone(),
        api.get_translation(ctx, "notify_copied_issue_url"),
        Some(&primary_hotkey("c")),
    ));

    actions.push(copy_action(
        ctx,
        api,
        icons::icon_action_copy_title(),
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

    actions.push(refresh_action(
        ctx,
        api,
        &format!("{scope}:refresh"),
        |_ctx, _api| {
            invalidate_issue_caches();
            Ok(())
        },
    ));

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
    viewer_avatar_url: Option<&str>,
    trigger_keyword: &str,
    comments: &[crate::types::GitHubIssueComment],
    include_view_issue: bool,
    now: i64,
) -> Option<QueryResult> {
    let repo_full_name = get_issue_repository_full_name(issue);
    if !repo_full_name.contains('/') {
        return None;
    }

    let mut tails = Vec::new();
    let updated_compact = format_compact_issue_date(&issue.updated_at, now);
    if !updated_compact.is_empty() {
        tails.push(QueryResultTail::text(updated_compact));
    }
    if issue.comments > 0 {
        tails.push(QueryResultTail::image(icon_comment()));
        tails.push(QueryResultTail::text(issue.comments.to_string()));
    }

    let mut sub_parts = vec![format!("{repo_full_name}#{}", issue.number)];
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

    let preview = build_issue_preview(
        ctx,
        api,
        settings,
        issue,
        &repo_full_name,
        viewer_login,
        viewer_avatar_url,
        comments,
        !include_view_issue,
        now,
    );

    let restore_data = HashMap::from([
        ("kind".to_string(), "issue".to_string()),
        ("repo".to_string(), repo_full_name.clone()),
        ("number".to_string(), issue.number.to_string()),
        ("detail".to_string(), (!include_view_issue).to_string()),
        ("trigger".to_string(), trigger_keyword.to_string()),
    ]);

    let mut res = QueryResult::new(issue.title.clone());
    res.id = format!("issue:{repo_full_name}:{}", issue.number);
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
        comments,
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
    let viewer = github::get_viewer(ctx, api, &settings.personal_access_token).ok();
    let viewer_login = viewer.as_ref().map(|v| v.login.clone()).unwrap_or_default();
    let viewer_avatar_url = viewer.map(|v| v.avatar_url).filter(|u| !u.trim().is_empty());
    let now = now_ms();

    let results = build_issue_result(
        ctx,
        api,
        settings,
        &issue,
        "",
        0,
        &viewer_login,
        viewer_avatar_url.as_deref(),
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

fn serialize_push_results_payload(
    query: &Query,
    results: &[QueryResult],
    default_hidden_preview: bool,
) -> Result<serde_json::Value, String> {
    let mut serialized_results = serde_json::to_value(results)
        .map_err(|e| format!("failed to serialize pushed results: {e}"))?;
    if default_hidden_preview {
        if let Some(items) = serialized_results.as_array_mut() {
            for item in items {
                if let Some(preview) = item.get_mut("Preview").and_then(|v| v.as_object_mut()) {
                    let has_data = preview
                        .get("PreviewData")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.is_empty());
                    if has_data {
                        preview.insert("DefaultHidden".to_string(), json!(true));
                    }
                }
            }
        }
    }
    Ok(json!({
        "query": query,
        "results": serialized_results,
    }))
}

fn push_query_results(
    query: &Query,
    results: &[QueryResult],
    default_hidden_preview: bool,
) -> bool {
    if results.is_empty() || query.id.is_empty() || query.session_id.is_empty() {
        return false;
    }
    let Ok(payload) = serialize_push_results_payload(query, results, default_hidden_preview) else {
        return false;
    };
    wox_plugin::abi::call_wox_api::<_, bool>("PushResults", &payload).unwrap_or(false)
}

fn dedupe_issue_sections(sections: Vec<IssueSection>) -> Vec<IssueSection> {
    let mut seen_ids = HashSet::new();
    sections
        .into_iter()
        .filter_map(|mut section| {
            section.issues.retain(|issue| seen_ids.insert(issue.id));
            if section.issues.is_empty() {
                None
            } else {
                Some(section)
            }
        })
        .collect()
}

fn filter_and_sort_issue_sections(
    mut sections: Vec<IssueSection>,
    selected_state: &str,
    issue_group: Option<IssueGroupFilter>,
    viewer_login: &str,
    selected_sort: IssueSort,
    settings_sort: IssueSort,
) -> Vec<IssueSection> {
    if selected_state == "open" {
        sections.retain(|s| s.group != "Recently Closed");
    } else if selected_state == "closed" {
        sections.retain(|s| s.group == "Recently Closed");
    }

    if let Some(issue_group) = issue_group {
        let group_name = issue_group.group_name();
        let viewer_lower = viewer_login.to_ascii_lowercase();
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

    if selected_sort != settings_sort {
        for section in &mut sections {
            section
                .issues
                .sort_by(|a, b| compare_issues(a, b, selected_sort));
        }
    }

    dedupe_issue_sections(sections)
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
    let include_closed = selected_state != "open";

    let mut pushed_issue_ids: HashSet<i64> = HashSet::new();
    let mut pushed_count_by_group: HashMap<String, i64> = HashMap::new();
    let issue_data = get_my_issues_streaming(
        ctx,
        api,
        settings,
        include_closed,
        |viewer_login, partial_sections| {
            let filtered = filter_and_sort_issue_sections(
                partial_sections.to_vec(),
                selected_state,
                parsed.issue_group,
                viewer_login,
                selected_sort,
                settings.issue_sort,
            );
            let mut delta = Vec::new();
            for section in &filtered {
                let group_title = get_issue_group_title(ctx, api, &section.group);
                let count = pushed_count_by_group
                    .entry(section.group.clone())
                    .or_insert(0);
                for issue in section
                    .issues
                    .iter()
                    .filter(|issue| matches_issue_search(issue, &parsed.search))
                {
                    if !pushed_issue_ids.insert(issue.id) {
                        continue;
                    }
                    if let Some(mut res) = build_issue_result(
                        ctx,
                        api,
                        settings,
                        issue,
                        &group_title,
                        section.group_score,
                        viewer_login,
                        None,
                        &query.trigger_keyword,
                        &[],
                        true,
                        now,
                    ) {
                        res.score = 1000i64.saturating_sub(*count);
                        *count += 1;
                        delta.push(res);
                    }
                }
            }
            if !delta.is_empty() {
                push_query_results(query, &delta, true);
            }
        },
    )?;

    let sections = filter_and_sort_issue_sections(
        issue_data.sections,
        selected_state,
        parsed.issue_group,
        &issue_data.viewer_login,
        selected_sort,
        settings.issue_sort,
    );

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
        let mut section_idx = 0i64;
        for issue in section
            .issues
            .iter()
            .filter(|issue| matches_issue_search(issue, &parsed.search))
        {
            if let Some(mut res) = build_issue_result(
                ctx,
                api,
                settings,
                issue,
                &group_title,
                section.group_score,
                &issue_data.viewer_login,
                None,
                &query.trigger_keyword,
                &[],
                true,
                now,
            ) {
                res.score = 1000i64.saturating_sub(section_idx);
                section_idx += 1;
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
        let mut empty = empty_state_result(
            api.get_translation(ctx, "empty_issues_title"),
            subtitle,
            api.get_translation(ctx, "group_issues"),
            100,
            icon_github(),
        );
        empty.actions.push(refresh_action(
            ctx,
            api,
            "empty-issues:refresh",
            |_ctx, _api| {
                invalidate_issue_caches();
                Ok(())
            },
        ));
        results.push(empty);
    }

    let mut resp = QueryResponse::from_results(results).with_refinements(refinements);
    resp.layout = QueryLayout::default().preview_width_ratio(1.0);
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
        let mut age_tail = QueryResultTail::text(&updated_compact);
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
        icons::icon_action_copy_url(),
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
        mark_all.icon = icons::icon_action_mark_all();
        mark_all.hotkey = primary_hotkey("shift+a");
        mark_all.prevent_hide_after_action = true;
        actions.push(mark_all);
    }

    actions.push(refresh_action(
        ctx,
        api,
        &format!("{scope}:refresh"),
        |ctx, api| {
            invalidate_notification_caches(ctx, api);
            Ok(())
        },
    ));

    let updated_readable = format_readable_utc(&n.updated_at);
    let updated_display = if updated_compact.is_empty() {
        updated_readable.as_str()
    } else {
        updated_compact.as_str()
    };
    let preview = WoxPreview::default().with_tags(vec![
        WoxPreviewTag {
            label: n.repository.full_name.clone(),
            tooltip: api.get_translation(ctx, "preview_repository"),
        },
        WoxPreviewTag {
            label: type_label.clone(),
            tooltip: api.get_translation(ctx, "preview_type"),
        },
        WoxPreviewTag {
            label: reason_label.clone(),
            tooltip: api.get_translation(ctx, "preview_reason"),
        },
        WoxPreviewTag {
            label: api.get_translation(ctx, if n.unread { "tail_unread" } else { "tail_read" }),
            tooltip: api.get_translation(ctx, "preview_unread"),
        },
        WoxPreviewTag {
            label: tf(ctx, api, "preview_updated_value", &[updated_display]),
            tooltip: format!(
                "{}: {} UTC",
                api.get_translation(ctx, "preview_updated"),
                updated_readable
            ),
        },
    ]);
    let _ = url;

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
        let mut empty = empty_state_result(
            api.get_translation(ctx, "empty_notifications_title"),
            subtitle,
            api.get_translation(ctx, "group_notifications"),
            100,
            icon_github(),
        );
        empty.actions.push(refresh_action(
            ctx,
            api,
            "empty-notifications:refresh",
            |ctx, api| {
                invalidate_notification_caches(ctx, api);
                Ok(())
            },
        ));
        results.push(empty);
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
    refresh: Option<QueryResultAction>,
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
    let mut actions = vec![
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
            icons::icon_action_copy_url(),
            &format!("{scope}:copy-repo-url"),
            &api.get_translation(ctx, "action_copy_repo_url"),
            repo.html_url.clone(),
            api.get_translation(ctx, "notify_copied_repo_url"),
            Some(&primary_hotkey("c")),
        ),
    ];
    if let Some(refresh_act) = refresh {
        actions.push(refresh_act);
    }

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
            let settings_refresh = settings.clone();
            let scope = repo.id.to_string();
            let refresh_act = refresh_action(
                ctx,
                api,
                &format!("{scope}:refresh"),
                move |ctx, api| refresh_starred_repos_cache(ctx, api, &settings_refresh),
            );
            let mut res = build_starred_repo_result(ctx, api, &repo, None, now, Some(refresh_act));
            res.score = 1000i64.saturating_sub(idx as i64);
            res
        })
        .collect();

    if results.is_empty() {
        let subtitle = if parsed.search.trim().is_empty() {
            api.get_translation(ctx, "empty_starred_default")
        } else if !is_starred_fully_synced(settings) {
            tf(ctx, api, "empty_starred_syncing", &[&parsed.search])
        } else {
            tf(ctx, api, "empty_starred_with_search", &[&parsed.search])
        };
        let mut empty = QueryResult::new(api.get_translation(ctx, "empty_starred_title"));
        empty.sub_title = subtitle;
        empty.icon = icon_github();
        let settings_refresh = settings.clone();
        empty.actions.push(refresh_action(
            ctx,
            api,
            "empty-starred:refresh",
            move |ctx, api| refresh_starred_repos_cache(ctx, api, &settings_refresh),
        ));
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
    open_list.icon = icons::icon_action_list();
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
    actions.push(refresh_action(
        ctx,
        api,
        &format!("{scope}:refresh"),
        |ctx, api| {
            invalidate_user_list_caches(ctx, api);
            Ok(())
        },
    ));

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
                let scope = repo.id.to_string();
                let refresh_act = refresh_action(
                    ctx,
                    api,
                    &format!("{scope}:refresh"),
                    |ctx, api| {
                        invalidate_user_list_caches(ctx, api);
                        Ok(())
                    },
                );
                let mut res =
                    build_starred_repo_result(ctx, api, &repo, None, now, Some(refresh_act));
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
            empty.actions.push(refresh_action(
                ctx,
                api,
                "empty-list-items:refresh",
                |ctx, api| {
                    invalidate_user_list_caches(ctx, api);
                    Ok(())
                },
            ));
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
        empty.actions.push(refresh_action(
            ctx,
            api,
            "empty-lists:refresh",
            |ctx, api| {
                invalidate_user_list_caches(ctx, api);
                Ok(())
            },
        ));
        results.push(empty);
    }

    Ok(QueryResponse::from_results(results))
}

fn build_user_repo_result(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    repo: &GitHubRepository,
    now: i64,
) -> QueryResult {
    let mut tails = Vec::new();
    if repo.is_private {
        tails.push(QueryResultTail::text(
            api.get_translation(ctx, "list_private_label"),
        ));
    }
    if repo.archived {
        tails.push(QueryResultTail::text(
            api.get_translation(ctx, "repo_archived_label"),
        ));
    }
    if let Some(lang) = repo.language.as_deref() {
        if !lang.trim().is_empty() {
            tails.push(QueryResultTail::text(lang));
        }
    }
    if repo.stargazers_count > 0 {
        let mut star_tail = QueryResultTail::text(repo.stargazers_count.to_string());
        star_tail.tooltip = tf(
            ctx,
            api,
            "repo_stars_tooltip",
            &[&repo.stargazers_count.to_string()],
        );
        tails.push(QueryResultTail::image(icon_star()));
        tails.push(star_tail);
    }
    if let Some(pushed_at) = repo.pushed_at.as_deref().or(repo.updated_at.as_deref()) {
        let compact = format_compact_issue_date(pushed_at, now);
        if !compact.is_empty() {
            let mut time_tail = QueryResultTail::text(compact);
            let tooltip_key = if repo.pushed_at.is_some() {
                "repo_pushed_tooltip"
            } else {
                "repo_updated_tooltip"
            };
            time_tail.tooltip = tf(ctx, api, tooltip_key, &[pushed_at]);
            tails.push(time_tail);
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
    let settings_refresh = settings.clone();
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
            icons::icon_action_copy_url(),
            &format!("{scope}:copy-repo-url"),
            &api.get_translation(ctx, "action_copy_repo_url"),
            repo.html_url.clone(),
            api.get_translation(ctx, "notify_copied_repo_url"),
            Some(&primary_hotkey("c")),
        ),
        refresh_action(ctx, api, &format!("{scope}:refresh"), move |ctx, api| {
            refresh_user_repos_cache(ctx, api, &settings_refresh)
        }),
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
    res.tails = tails;
    res.actions = actions;
    res
}

fn query_repos(
    ctx: &Context,
    api: &WoxApi,
    query: &Query,
    parsed: &ParsedPluginQuery,
    settings: &PluginSettings,
) -> PluginResult<QueryResponse> {
    let repos = list_user_repos(ctx, api, settings)?;
    let now = now_ms();

    let visibility = query
        .refinements
        .get(REFINEMENT_REPO_VISIBILITY_ID)
        .map(|s| RepoVisibility::from_str(s))
        .unwrap_or(RepoVisibility::All);
    let selected_sort = query
        .refinements
        .get(REFINEMENT_REPO_SORT_ID)
        .map(|s| RepoSort::from_str(s))
        .unwrap_or(RepoSort::PushedDesc);

    let refinements = vec![
        QueryRefinement::single_select(
            REFINEMENT_REPO_VISIBILITY_ID,
            api.get_translation(ctx, "refinement_visibility_label"),
            vec![
                QueryRefinementOption::new(
                    "all",
                    api.get_translation(ctx, "refinement_visibility_all"),
                ),
                QueryRefinementOption::new(
                    "public",
                    api.get_translation(ctx, "refinement_visibility_public"),
                ),
                QueryRefinementOption::new(
                    "private",
                    api.get_translation(ctx, "refinement_visibility_private"),
                ),
            ],
        )
        .with_default_value(vec!["all".to_string()])
        .with_hotkey(primary_hotkey("v")),
        QueryRefinement::sort(
            REFINEMENT_REPO_SORT_ID,
            api.get_translation(ctx, "refinement_sort_label"),
            vec![
                QueryRefinementOption::new("pushed-desc", api.get_translation(ctx, "sort_pushed_desc")),
                QueryRefinementOption::new(
                    "updated-desc",
                    api.get_translation(ctx, "sort_updated_desc"),
                ),
                QueryRefinementOption::new("stars-desc", api.get_translation(ctx, "sort_stars_desc")),
                QueryRefinementOption::new("name-asc", api.get_translation(ctx, "sort_name_asc")),
            ],
        )
        .with_default_value(vec![RepoSort::PushedDesc.as_str().to_string()])
        .with_hotkey(primary_hotkey("o")),
    ];

    let mut filtered: Vec<GitHubRepository> = repos
        .into_iter()
        .filter(|repo| match visibility {
            RepoVisibility::All => true,
            RepoVisibility::Public => !repo.is_private,
            RepoVisibility::Private => repo.is_private,
        })
        .filter(|repo| matches_repository_search(repo, &parsed.search))
        .collect();
    filtered.sort_by(|a, b| compare_user_repos(a, b, selected_sort));

    let mut results: Vec<QueryResult> = filtered
        .into_iter()
        .enumerate()
        .map(|(idx, repo)| {
            let mut res = build_user_repo_result(ctx, api, settings, &repo, now);
            res.score = 1000i64.saturating_sub(idx as i64);
            res
        })
        .collect();

    if results.is_empty() {
        let subtitle = if parsed.search.trim().is_empty() {
            api.get_translation(ctx, "empty_repos_default")
        } else {
            tf(ctx, api, "empty_repos_with_search", &[&parsed.search])
        };
        let mut empty = empty_state_result(
            api.get_translation(ctx, "empty_repos_title"),
            subtitle,
            api.get_translation(ctx, "group_repos"),
            100,
            icon_repo(),
        );
        let settings_refresh = settings.clone();
        empty.actions.push(refresh_action(
            ctx,
            api,
            "empty-repos:refresh",
            move |ctx, api| refresh_user_repos_cache(ctx, api, &settings_refresh),
        ));
        results.push(empty);
    }

    Ok(QueryResponse::from_results(results).with_refinements(refinements))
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
        sync_user_repos_if_stale(ctx, api, &settings);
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
                invalidate_user_repos_caches(ctx, api);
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
            QueryMode::Repos => query_repos(ctx, api, &query, &parsed, &settings),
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
                let viewer = github::get_viewer(ctx, api, &settings.personal_access_token).ok();
                let viewer_login = viewer.as_ref().map(|v| v.login.clone()).unwrap_or_default();
                let viewer_avatar_url = viewer.map(|v| v.avatar_url).filter(|u| !u.trim().is_empty());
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
                    viewer_avatar_url.as_deref(),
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
                    None,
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

    #[test]
    fn dedupe_issue_sections_preserves_higher_priority_group() {
        let make_issue = |id: i64| GitHubIssue {
            id,
            number: id,
            title: format!("Issue #{id}"),
            state: "open".to_string(),
            ..Default::default()
        };
        let sections = vec![
            IssueSection {
                group: "Created".to_string(),
                group_score: 400,
                issues: vec![make_issue(1)],
            },
            IssueSection {
                group: "Assigned".to_string(),
                group_score: 300,
                issues: vec![make_issue(1), make_issue(2)],
            },
            IssueSection {
                group: "Mentioned".to_string(),
                group_score: 200,
                issues: vec![make_issue(2), make_issue(3)],
            },
        ];

        let deduped = dedupe_issue_sections(sections);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[0].group, "Created");
        assert_eq!(deduped[0].issues.iter().map(|i| i.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(deduped[1].group, "Assigned");
        assert_eq!(deduped[1].issues.iter().map(|i| i.id).collect::<Vec<_>>(), vec![2]);
        assert_eq!(deduped[2].group, "Mentioned");
        assert_eq!(deduped[2].issues.iter().map(|i| i.id).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn filter_and_sort_issue_sections_respects_state_and_group() {
        let make_issue = |id: i64, state: &str| GitHubIssue {
            id,
            number: id,
            title: format!("Issue #{id}"),
            state: state.to_string(),
            ..Default::default()
        };
        let sections = vec![
            IssueSection {
                group: "Assigned".to_string(),
                group_score: 300,
                issues: vec![make_issue(1, "open")],
            },
            IssueSection {
                group: "Mentioned".to_string(),
                group_score: 200,
                issues: vec![make_issue(1, "open"), make_issue(2, "open")],
            },
            IssueSection {
                group: "Recently Closed".to_string(),
                group_score: 100,
                issues: vec![make_issue(3, "closed")],
            },
        ];

        let open_only = filter_and_sort_issue_sections(
            sections.clone(),
            "open",
            None,
            "qianlifeng",
            IssueSort::UpdatedDesc,
            IssueSort::UpdatedDesc,
        );
        assert_eq!(open_only.len(), 2);
        assert_eq!(open_only[0].group, "Assigned");
        assert_eq!(open_only[1].group, "Mentioned");
        assert_eq!(open_only[1].issues.iter().map(|i| i.id).collect::<Vec<_>>(), vec![2]);

        let closed_only = filter_and_sort_issue_sections(
            sections,
            "closed",
            None,
            "qianlifeng",
            IssueSort::UpdatedDesc,
            IssueSort::UpdatedDesc,
        );
        assert_eq!(closed_only.len(), 1);
        assert_eq!(closed_only[0].group, "Recently Closed");
        assert_eq!(closed_only[0].issues.iter().map(|i| i.id).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn serialize_push_results_payload_marks_preview_default_hidden() {
        let query = Query {
            id: "q1".to_string(),
            session_id: "s1".to_string(),
            ..Default::default()
        };
        let mut res = QueryResult::new("Issue #1");
        res.preview = WoxPreview::wox_view("doc-1", r#"{"version":1,"root":{"type":"text","props":{"text":"hi"}}}"#);

        let payload = serialize_push_results_payload(&query, &[res], true).expect("serialize");
        let preview = &payload["results"][0]["Preview"];
        assert_eq!(preview["DefaultHidden"], true);
        assert!(!preview["PreviewData"].as_str().unwrap_or_default().is_empty());
    }
}
