use crate::format::build_notification_url;
use crate::github::{
    compare_starred_repos, get_issue_assignee_logins, get_issue_by_ref,
    get_issue_repository_full_name, get_my_issues, get_subject_state, is_repository_allowed,
    list_issue_comments, list_notifications, list_starred_repos, list_user_list_items,
    list_user_lists, mark_notification_as_done, mark_notification_as_read, matches_issue_search,
    matches_notification_search, matches_repository_search, unsubscribe_from_notification,
};
use crate::settings::get_settings;
use crate::types::{
    GitHubIssue, GitHubNotification, GitHubRepository, GitHubUserList, PluginSettings, StarredSort,
};
use serde::Serialize;
use serde_json::{Map, Value};
use wox_plugin::{Context, InvokePluginToolHandlerOption, InvokePluginToolHandlerResult, WoxApi};

const DEFAULT_STARRED_LIMIT: usize = 30;
const DEFAULT_LISTS_LIMIT: usize = 50;

#[derive(Serialize)]
struct NotificationToolItem {
    id: String,
    unread: bool,
    reason: String,
    updated_at: String,
    repository: String,
    #[serde(rename = "type")]
    subject_type: String,
    title: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject_state: Option<String>,
}

#[derive(Serialize)]
struct ListNotificationsOutput {
    unread_count: usize,
    total: usize,
    notifications: Vec<NotificationToolItem>,
}

#[derive(Serialize)]
struct MarkNotificationOutput {
    thread_id: String,
    action: String,
}

#[derive(Serialize)]
struct IssueToolItem {
    group: String,
    repository: String,
    number: i64,
    title: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    assignees: Vec<String>,
    labels: Vec<String>,
    comments: i64,
    created_at: String,
    updated_at: String,
    url: String,
}

#[derive(Serialize)]
struct ListIssuesOutput {
    viewer: String,
    total: usize,
    issues: Vec<IssueToolItem>,
}

#[derive(Serialize)]
struct IssueCommentToolItem {
    id: i64,
    author: String,
    body: String,
    created_at: String,
}

#[derive(Serialize)]
struct GetIssueOutput {
    repository: String,
    number: i64,
    title: String,
    body: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    assignees: Vec<String>,
    labels: Vec<String>,
    comments_count: i64,
    created_at: String,
    updated_at: String,
    url: String,
    comments: Vec<IssueCommentToolItem>,
}

#[derive(Serialize)]
struct RepositoryToolItem {
    full_name: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    stars: i64,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    starred_at: Option<String>,
}

#[derive(Serialize)]
struct ListStarredReposOutput {
    total: usize,
    repositories: Vec<RepositoryToolItem>,
}

#[derive(Serialize)]
struct StarListToolItem {
    id: String,
    name: String,
    slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    is_private: bool,
    items_count: i64,
}

#[derive(Serialize)]
struct ListStarListsOutput {
    viewer: String,
    total_lists: usize,
    lists: Vec<StarListToolItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repositories: Option<Vec<RepositoryToolItem>>,
}

fn to_output_result<T: Serialize>(value: T) -> InvokePluginToolHandlerResult {
    match serde_json::to_value(value) {
        Ok(Value::Object(map)) => InvokePluginToolHandlerResult::ok(map),
        Ok(_) => InvokePluginToolHandlerResult::err(
            "EXECUTION_FAILED",
            "tool output did not serialize to a JSON object",
        ),
        Err(err) => InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err.to_string()),
    }
}

fn arg_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn arg_bool(args: &Map<String, Value>, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

fn arg_limit(args: &Map<String, Value>, default_limit: usize) -> usize {
    args.get("limit")
        .and_then(|v| v.as_i64())
        .map(|n| (n.clamp(1, 100)) as usize)
        .unwrap_or_else(|| default_limit.clamp(1, 100))
}

fn non_empty_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn notification_to_tool_item(
    n: &GitHubNotification,
    subject_state: Option<String>,
) -> NotificationToolItem {
    NotificationToolItem {
        id: n.id.clone(),
        unread: n.unread,
        reason: n.reason.clone(),
        updated_at: n.updated_at.clone(),
        repository: n.repository.full_name.clone(),
        subject_type: n.subject.subject_type.clone(),
        title: n.subject.title.clone(),
        url: build_notification_url(n),
        subject_state: subject_state.filter(|s| !s.trim().is_empty()),
    }
}

fn issue_to_tool_item(group: &str, issue: &GitHubIssue) -> IssueToolItem {
    IssueToolItem {
        group: group.to_string(),
        repository: get_issue_repository_full_name(issue),
        number: issue.number,
        title: issue.title.clone(),
        state: issue.state.clone(),
        state_reason: non_empty_opt(issue.state_reason.as_deref()),
        author: non_empty_opt(issue.user.as_ref().map(|u| u.login.as_str())),
        assignees: get_issue_assignee_logins(issue)
            .into_iter()
            .map(ToOwned::to_owned)
            .collect(),
        labels: issue
            .labels
            .iter()
            .map(|l| l.name.clone())
            .filter(|n| !n.is_empty())
            .collect(),
        comments: issue.comments,
        created_at: issue.created_at.clone(),
        updated_at: issue.updated_at.clone(),
        url: issue.html_url.clone(),
    }
}

fn repo_to_tool_item(repo: &GitHubRepository, include_starred_at: bool) -> RepositoryToolItem {
    RepositoryToolItem {
        full_name: repo.full_name.clone(),
        name: repo.name.clone(),
        description: non_empty_opt(repo.description.as_deref()),
        language: non_empty_opt(repo.language.as_deref()),
        stars: repo.stargazers_count,
        url: repo.html_url.clone(),
        starred_at: if include_starred_at {
            non_empty_opt(repo.starred_at.as_deref())
        } else {
            None
        },
    }
}

fn star_list_to_tool_item(list: &GitHubUserList) -> StarListToolItem {
    StarListToolItem {
        id: list.id.clone(),
        name: list.name.clone(),
        slug: list.slug.clone(),
        description: non_empty_opt(list.description.as_deref()),
        is_private: list.is_private,
        items_count: list.items_count,
    }
}

fn filter_notifications_for_tool(
    notifications: &[GitHubNotification],
    settings: &PluginSettings,
    unread_only: bool,
    repository: Option<&str>,
    subject_type: Option<&str>,
    query: Option<&str>,
    limit: usize,
) -> (usize, usize, Vec<GitHubNotification>) {
    let allowed: Vec<&GitHubNotification> = notifications
        .iter()
        .filter(|n| is_repository_allowed(&n.repository.full_name, settings))
        .collect();
    let unread_count = allowed.iter().filter(|n| n.unread).count();

    let mut filtered: Vec<GitHubNotification> = allowed
        .into_iter()
        .filter(|n| !unread_only || n.unread)
        .filter(|n| {
            repository
                .map(|r| n.repository.full_name.eq_ignore_ascii_case(r))
                .unwrap_or(true)
        })
        .filter(|n| {
            subject_type
                .map(|t| n.subject.subject_type.eq_ignore_ascii_case(t))
                .unwrap_or(true)
        })
        .filter(|n| {
            query
                .map(|q| matches_notification_search(n, q))
                .unwrap_or(true)
        })
        .cloned()
        .collect();

    let total = filtered.len();
    filtered.truncate(limit);
    (unread_count, total, filtered)
}

fn filter_starred_repos_for_tool(
    repos: &[GitHubRepository],
    query: Option<&str>,
    language: Option<&str>,
    sort: StarredSort,
    limit: usize,
) -> (usize, Vec<GitHubRepository>) {
    let mut filtered: Vec<GitHubRepository> = repos
        .iter()
        .filter(|repo| {
            query
                .map(|q| matches_repository_search(repo, q))
                .unwrap_or(true)
        })
        .filter(|repo| {
            language
                .map(|lang| {
                    repo.language
                        .as_deref()
                        .map(|l| l.eq_ignore_ascii_case(lang))
                        .unwrap_or(false)
                })
                .unwrap_or(true)
        })
        .cloned()
        .collect();

    filtered.sort_by(|a, b| compare_starred_repos(a, b, sort));
    let total = filtered.len();
    filtered.truncate(limit);
    (total, filtered)
}

fn issue_group_matches(section_group: &str, group_filter: &str) -> bool {
    match group_filter {
        "all" => true,
        "created" => section_group == "Created",
        "assigned" => section_group == "Assigned",
        "mentioned" => section_group == "Mentioned",
        "recently_closed" => section_group == "Recently Closed",
        _ => false,
    }
}

fn handle_list_notifications(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    args: &Map<String, Value>,
) -> InvokePluginToolHandlerResult {
    let limit = arg_limit(args, settings.number_of_results);
    let mut fetch_settings = settings.clone();
    fetch_settings.number_of_results = fetch_settings.number_of_results.max(limit).clamp(1, 100);

    let notifications = match list_notifications(ctx, api, &fetch_settings) {
        Ok(items) => items,
        Err(err) => return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err),
    };

    let unread_only = arg_bool(args, "unread_only").unwrap_or(false);
    let repository = arg_str(args, "repository");
    let subject_type = arg_str(args, "type");
    let query = arg_str(args, "query");

    let (unread_count, total, selected) = filter_notifications_for_tool(
        &notifications,
        &fetch_settings,
        unread_only,
        repository,
        subject_type,
        query,
        limit,
    );

    let items = selected
        .iter()
        .map(|n| notification_to_tool_item(n, get_subject_state(n.subject.url.as_deref())))
        .collect();

    to_output_result(ListNotificationsOutput {
        unread_count,
        total,
        notifications: items,
    })
}

fn handle_mark_notification(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    args: &Map<String, Value>,
) -> InvokePluginToolHandlerResult {
    let Some(thread_id) = arg_str(args, "thread_id") else {
        return InvokePluginToolHandlerResult::err(
            "INVALID_ARGUMENTS",
            "thread_id must be a non-empty string",
        );
    };
    let action = arg_str(args, "action").unwrap_or("read");
    let res = match action {
        "read" => mark_notification_as_read(ctx, api, settings, thread_id),
        "done" => mark_notification_as_done(ctx, api, settings, thread_id),
        "unsubscribe" => unsubscribe_from_notification(ctx, api, settings, thread_id),
        _ => {
            return InvokePluginToolHandlerResult::err(
                "INVALID_ARGUMENTS",
                format!("unsupported action: {action}"),
            );
        }
    };

    if let Err(err) = res {
        return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err);
    }

    to_output_result(MarkNotificationOutput {
        thread_id: thread_id.to_string(),
        action: action.to_string(),
    })
}

fn handle_list_issues(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    args: &Map<String, Value>,
) -> InvokePluginToolHandlerResult {
    let group_filter = arg_str(args, "group").unwrap_or("all");
    if !matches!(
        group_filter,
        "all" | "created" | "assigned" | "mentioned" | "recently_closed"
    ) {
        return InvokePluginToolHandlerResult::err(
            "INVALID_ARGUMENTS",
            format!("unsupported group: {group_filter}"),
        );
    }

    let limit = arg_limit(args, settings.number_of_results);
    let mut fetch_settings = settings.clone();
    fetch_settings.number_of_results = fetch_settings.number_of_results.max(limit).clamp(1, 100);
    if group_filter == "recently_closed" {
        fetch_settings.show_recently_closed = true;
    }

    let issues_result = match get_my_issues(ctx, api, &fetch_settings) {
        Ok(res) => res,
        Err(err) => return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err),
    };

    let repository = arg_str(args, "repository");
    let query = arg_str(args, "query");

    let mut matched = Vec::new();
    for section in &issues_result.sections {
        if !issue_group_matches(&section.group, group_filter) {
            continue;
        }
        for issue in &section.issues {
            if let Some(repo) = repository {
                if !get_issue_repository_full_name(issue).eq_ignore_ascii_case(repo) {
                    continue;
                }
            }
            if let Some(q) = query {
                if !matches_issue_search(issue, q) {
                    continue;
                }
            }
            matched.push(issue_to_tool_item(&section.group, issue));
        }
    }

    let total = matched.len();
    matched.truncate(limit);

    to_output_result(ListIssuesOutput {
        viewer: issues_result.viewer_login,
        total,
        issues: matched,
    })
}

fn handle_get_issue(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    args: &Map<String, Value>,
) -> InvokePluginToolHandlerResult {
    let Some(owner) = arg_str(args, "owner") else {
        return InvokePluginToolHandlerResult::err(
            "INVALID_ARGUMENTS",
            "owner must be a non-empty string",
        );
    };
    let Some(repo) = arg_str(args, "repo") else {
        return InvokePluginToolHandlerResult::err(
            "INVALID_ARGUMENTS",
            "repo must be a non-empty string",
        );
    };
    let Some(number) = args.get("number").and_then(|v| v.as_i64()).filter(|&n| n >= 1) else {
        return InvokePluginToolHandlerResult::err(
            "INVALID_ARGUMENTS",
            "number must be an integer >= 1",
        );
    };
    let include_comments = arg_bool(args, "include_comments").unwrap_or(true);

    let issue = match get_issue_by_ref(ctx, api, settings, owner, repo, number) {
        Ok(item) => item,
        Err(err) => return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err),
    };

    let comments = if include_comments {
        list_issue_comments(ctx, api, settings, owner, repo, number)
            .into_iter()
            .map(|c| IssueCommentToolItem {
                id: c.id,
                author: c
                    .user
                    .map(|u| u.login)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "unknown".to_string()),
                body: c.body.unwrap_or_default(),
                created_at: c.created_at,
            })
            .collect()
    } else {
        Vec::new()
    };

    to_output_result(GetIssueOutput {
        repository: get_issue_repository_full_name(&issue),
        number: issue.number,
        title: issue.title.clone(),
        body: issue.body.clone().unwrap_or_default(),
        state: issue.state.clone(),
        state_reason: non_empty_opt(issue.state_reason.as_deref()),
        author: non_empty_opt(issue.user.as_ref().map(|u| u.login.as_str())),
        assignees: get_issue_assignee_logins(&issue)
            .into_iter()
            .map(ToOwned::to_owned)
            .collect(),
        labels: issue
            .labels
            .iter()
            .map(|l| l.name.clone())
            .filter(|n| !n.is_empty())
            .collect(),
        comments_count: issue.comments,
        created_at: issue.created_at,
        updated_at: issue.updated_at,
        url: issue.html_url,
        comments,
    })
}

fn handle_list_starred_repos(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    args: &Map<String, Value>,
) -> InvokePluginToolHandlerResult {
    let repos = match list_starred_repos(ctx, api, settings) {
        Ok(items) => items,
        Err(err) => return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err),
    };

    let query = arg_str(args, "query");
    let language = arg_str(args, "language");
    let sort = match arg_str(args, "sort").unwrap_or("starred_desc") {
        "stars_desc" => StarredSort::StarsDesc,
        "starred_desc" => StarredSort::StarredDesc,
        other => {
            return InvokePluginToolHandlerResult::err(
                "INVALID_ARGUMENTS",
                format!("unsupported sort: {other}"),
            );
        }
    };
    let limit = arg_limit(args, DEFAULT_STARRED_LIMIT);

    let (total, selected) = filter_starred_repos_for_tool(&repos, query, language, sort, limit);
    let repositories = selected
        .iter()
        .map(|r| repo_to_tool_item(r, true))
        .collect();

    to_output_result(ListStarredReposOutput {
        total,
        repositories,
    })
}

fn matches_star_list_query(list: &GitHubUserList, query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    list.name.to_ascii_lowercase().contains(&lower)
        || list.slug.to_ascii_lowercase().contains(&lower)
        || list
            .description
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains(&lower)
}

fn handle_list_star_lists(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    args: &Map<String, Value>,
) -> InvokePluginToolHandlerResult {
    let result = match list_user_lists(ctx, api, settings) {
        Ok(res) => res,
        Err(err) => return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err),
    };

    let query = arg_str(args, "query");
    let limit = arg_limit(args, DEFAULT_LISTS_LIMIT);

    if let Some(list_name) = arg_str(args, "list_name") {
        let Some(matched_list) = result
            .lists
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(list_name) || l.slug.eq_ignore_ascii_case(list_name))
        else {
            return InvokePluginToolHandlerResult::err(
                "LIST_NOT_FOUND",
                format!("star list not found: {list_name}"),
            );
        };

        let repos = match list_user_list_items(ctx, api, settings, &matched_list.id) {
            Ok(items) => items,
            Err(err) => return InvokePluginToolHandlerResult::err("EXECUTION_FAILED", err),
        };

        let mut filtered_repos: Vec<RepositoryToolItem> = repos
            .iter()
            .filter(|repo| {
                query
                    .map(|q| matches_repository_search(repo, q))
                    .unwrap_or(true)
            })
            .map(|r| repo_to_tool_item(r, false))
            .collect();
        filtered_repos.truncate(limit);

        return to_output_result(ListStarListsOutput {
            viewer: result.viewer_login,
            total_lists: result.lists.len(),
            lists: vec![star_list_to_tool_item(matched_list)],
            repositories: Some(filtered_repos),
        });
    }

    let mut lists: Vec<StarListToolItem> = result
        .lists
        .iter()
        .filter(|list| {
            query
                .map(|q| matches_star_list_query(list, q))
                .unwrap_or(true)
        })
        .map(star_list_to_tool_item)
        .collect();
    let total_lists = lists.len();
    lists.truncate(limit);

    to_output_result(ListStarListsOutput {
        viewer: result.viewer_login,
        total_lists,
        lists,
        repositories: None,
    })
}

pub fn handle_manifest_tool(
    ctx: &Context,
    api: &WoxApi,
    handler: &str,
    option: InvokePluginToolHandlerOption,
) -> InvokePluginToolHandlerResult {
    if !matches!(
        handler,
        "list_notifications"
            | "mark_notification"
            | "list_issues"
            | "get_issue"
            | "list_starred_repos"
            | "list_star_lists"
    ) {
        return InvokePluginToolHandlerResult::err(
            "TOOL_NOT_FOUND",
            format!("unhandled manifest tool handler: {handler}"),
        );
    }

    let settings = get_settings(ctx, api);
    if settings.personal_access_token.trim().is_empty() {
        return InvokePluginToolHandlerResult::err(
            "TOKEN_REQUIRED",
            "GitHub Personal Access Token is not configured in plugin settings.",
        );
    }

    let args = &option.arguments;
    match handler {
        "list_notifications" => handle_list_notifications(ctx, api, &settings, args),
        "mark_notification" => handle_mark_notification(ctx, api, &settings, args),
        "list_issues" => handle_list_issues(ctx, api, &settings, args),
        "get_issue" => handle_get_issue(ctx, api, &settings, args),
        "list_starred_repos" => handle_list_starred_repos(ctx, api, &settings, args),
        "list_star_lists" => handle_list_star_lists(ctx, api, &settings, args),
        _ => InvokePluginToolHandlerResult::err(
            "TOOL_NOT_FOUND",
            format!("unhandled manifest tool handler: {handler}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        GitHubLabel, GitHubNotificationRepo, GitHubNotificationSubject, GitHubUser,
        RepositoryFilterMode,
    };

    #[test]
    fn plugin_json_declares_valid_plugin_tools_and_i18n() {
        let raw = include_str!("../plugin.json");
        let manifest: Value = serde_json::from_str(raw).expect("plugin.json must be valid JSON");

        let tools = manifest["PluginTools"]
            .as_array()
            .expect("PluginTools must be an array");
        assert_eq!(tools.len(), 6);

        let expected_names = [
            "list_notifications",
            "mark_notification",
            "list_issues",
            "get_issue",
            "list_starred_repos",
            "list_star_lists",
        ];
        let en = manifest["I18n"]["en_US"]
            .as_object()
            .expect("en_US i18n map");
        let zh = manifest["I18n"]["zh_CN"]
            .as_object()
            .expect("zh_CN i18n map");

        for (idx, tool) in tools.iter().enumerate() {
            let name = tool["Name"].as_str().expect("Name must be string");
            assert_eq!(name, expected_names[idx]);
            let handler = tool["Handler"].as_str().expect("Handler must be string");
            assert_eq!(handler, name);
            assert!(handler
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'));

            let desc = tool["Description"]
                .as_str()
                .expect("Description must be string");
            let key = desc
                .strip_prefix("i18n:")
                .expect("tool Description must use i18n key");
            assert!(en.contains_key(key), "missing en_US key {key}");
            assert!(zh.contains_key(key), "missing zh_CN key {key}");
        }
    }

    #[test]
    fn handle_manifest_tool_rejects_unknown_handler() {
        let ctx = Context::default();
        let api = WoxApi::default();
        let res = handle_manifest_tool(
            &ctx,
            &api,
            "unknown_tool",
            InvokePluginToolHandlerOption::default(),
        );
        assert!(res.output.is_none());
        let err = res.error.expect("expected error");
        assert_eq!(err.code, "TOOL_NOT_FOUND");
    }

    #[test]
    fn filter_notifications_and_serialization_omit_none_fields() {
        let notifications = vec![
            GitHubNotification {
                id: "1".into(),
                unread: true,
                reason: "mention".into(),
                updated_at: "2026-12-06T00:00:00Z".into(),
                subject: GitHubNotificationSubject {
                    subject_type: "Issue".into(),
                    title: "Fix bug".into(),
                    url: Some("https://api.github.com/repos/Wox-launcher/Wox/issues/10".into()),
                    latest_comment_url: None,
                },
                repository: GitHubNotificationRepo {
                    full_name: "Wox-launcher/Wox".into(),
                    html_url: "https://github.com/Wox-launcher/Wox".into(),
                },
            },
            GitHubNotification {
                id: "2".into(),
                unread: false,
                reason: "subscribed".into(),
                updated_at: "2026-12-05T00:00:00Z".into(),
                subject: GitHubNotificationSubject {
                    subject_type: "PullRequest".into(),
                    title: "PR".into(),
                    url: None,
                    latest_comment_url: None,
                },
                repository: GitHubNotificationRepo {
                    full_name: "other/repo".into(),
                    html_url: "https://github.com/other/repo".into(),
                },
            },
        ];

        let settings = PluginSettings {
            personal_access_token: String::new(),
            number_of_results: 20,
            issue_sort: crate::types::IssueSort::UpdatedDesc,
            show_created: true,
            show_assigned: true,
            show_mentioned: true,
            show_recently_closed: false,
            repository_filter_mode: RepositoryFilterMode::Include,
            repository_list: vec!["wox-launcher/wox".into()],
        };

        let (unread_count, total, selected) = filter_notifications_for_tool(
            &notifications,
            &settings,
            true,
            None,
            Some("issue"),
            Some("bug"),
            10,
        );
        assert_eq!(unread_count, 1);
        assert_eq!(total, 1);
        assert_eq!(selected.len(), 1);

        let out = to_output_result(ListNotificationsOutput {
            unread_count,
            total,
            notifications: vec![notification_to_tool_item(&selected[0], None)],
        });
        let map = out.output.expect("expected output");
        let item = map["notifications"][0].as_object().unwrap();
        assert!(!item.contains_key("subject_state"));
        assert_eq!(item["id"], "1");
        assert_eq!(item["unread"], true);
    }

    #[test]
    fn issue_and_starred_tool_serialization_omits_optional_none_fields() {
        let issue = GitHubIssue {
            id: 1,
            number: 42,
            title: "Test".into(),
            body: None,
            state: "open".into(),
            state_reason: None,
            html_url: "https://github.com/Wox-launcher/Wox/issues/42".into(),
            repository_url: "https://api.github.com/repos/Wox-launcher/Wox".into(),
            comments: 0,
            created_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-02T00:00:00Z".into(),
            user: Some(GitHubUser {
                login: "qianlifeng".into(),
                avatar_url: String::new(),
            }),
            assignees: vec![],
            labels: vec![GitHubLabel {
                name: "bug".into(),
                color: "ff0000".into(),
            }],
            pull_request: None,
        };
        let item = serde_json::to_value(issue_to_tool_item("Created", &issue)).unwrap();
        let obj = item.as_object().unwrap();
        assert!(!obj.contains_key("state_reason"));
        assert_eq!(obj["author"], "qianlifeng");
        assert_eq!(obj["labels"][0], "bug");

        let repos = vec![
            GitHubRepository {
                id: 1,
                name: "a".into(),
                full_name: "u/a".into(),
                description: None,
                language: Some("Rust".into()),
                stargazers_count: 10,
                html_url: "https://github.com/u/a".into(),
                starred_at: None,
                owner: None,
                ..Default::default()
            },
            GitHubRepository {
                id: 2,
                name: "b".into(),
                full_name: "u/b".into(),
                description: Some("desc".into()),
                language: Some("Go".into()),
                stargazers_count: 50,
                html_url: "https://github.com/u/b".into(),
                starred_at: None,
                owner: None,
                ..Default::default()
            },
        ];
        let (total, filtered) =
            filter_starred_repos_for_tool(&repos, None, Some("rust"), StarredSort::StarsDesc, 10);
        assert_eq!(total, 1);
        let repo_json = serde_json::to_value(repo_to_tool_item(&filtered[0], true)).unwrap();
        let repo_obj = repo_json.as_object().unwrap();
        assert!(!repo_obj.contains_key("description"));
        assert!(!repo_obj.contains_key("starred_at"));
        assert_eq!(repo_obj["language"], "Rust");
    }
}
