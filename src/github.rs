use crate::format::{
    format_date_days_ago, get_notification_reason_label,
    get_notification_subject_state_from_api_data, get_notification_type_title, now_ms,
    parse_rfc3339_ms, DAY_MS,
};
use crate::types::{
    GitHubIssue, GitHubIssueComment, GitHubNotification, GitHubNotificationRepo, GitHubRepository,
    GitHubUser, GitHubUserList, GitHubViewer, IssueSection, IssueSort, MyIssuesResult,
    PluginSettings, RepoSort, RepositoryFilterMode, StarListsResult, StarredSort,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use wox_plugin::{
    Context, DbExecOption, DbQueryOption, DbScope, DbStatement, DeleteCacheOption,
    HttpFetchBatchOption, HttpFetchOption, HttpFetchResult, LogLevel, ReadCacheOption, WoxApi,
    WriteCacheOption,
};

const API_BASE: &str = "https://api.github.com";
const USER_AGENT: &str = "Wox.Plugin.Github/1.0.0";
const CACHE_DB: &str = "github_cache";
const SUBJECT_STATE_CACHE_KEY: &str = "subject-state";
const STAR_LISTS_CACHE_KEY: &str = "star-lists";
const USER_REPOS_CACHE_KEY: &str = "user-repos";

const MAX_OPEN_ISSUE_AGE_DAYS: i64 = 365;
const VIEWER_CACHE_TTL_MS: i64 = 10 * 60 * 1000;
const ISSUE_CACHE_TTL_MS: i64 = 45 * 1000;
const NOTIFICATION_CACHE_TTL_MS: i64 = 20 * 1000;
const STARRED_FIRST_PAGE_TTL_MS: i64 = 5 * 60 * 1000;
const STARRED_FULL_SYNC_TTL_MS: i64 = 2 * 60 * 60 * 1000;
const STARRED_STALE_MAX_AGE_MS: i64 = 7 * DAY_MS;
const STARRED_PER_PAGE: usize = 100;
const STARRED_BATCH_CONCURRENCY: usize = 5;
const STARRED_INITIAL_QUERY_MAX_PAGES: usize = 6;
const STARRED_MAX_PAGES: usize = 200;
const USER_REPOS_FIRST_PAGE_TTL_MS: i64 = 5 * 60 * 1000;
const USER_REPOS_FULL_SYNC_TTL_MS: i64 = 30 * 60 * 1000;
const USER_REPOS_PER_PAGE: usize = 100;
const USER_REPOS_INITIAL_QUERY_MAX_PAGES: usize = 6;
const USER_REPOS_MAX_PAGES: usize = 100;
const LISTS_CACHE_TTL_MS: i64 = 10 * 60 * 1000;
const LISTS_ITEMS_CACHE_TTL_MS: i64 = 10 * 60 * 1000;
const ISSUE_COMMENT_PAGE_SIZE: usize = 50;
const ISSUE_SEARCH_BATCH_SIZE: usize = 5;

#[derive(Clone)]
struct CacheEntry<T> {
    expires_at: i64,
    value: T,
}

#[derive(Clone)]
struct StarredCacheRecord {
    repos: Vec<GitHubRepository>,
    first_page_synced_at: i64,
    full_synced_at: i64,
}

#[derive(Clone)]
struct UserReposCacheRecord {
    repos: Vec<GitHubRepository>,
    first_page_synced_at: i64,
    full_synced_at: i64,
}

#[derive(Serialize, Deserialize)]
struct PersistedUserReposCache {
    key: String,
    #[serde(rename = "fetchedAt")]
    fetched_at: i64,
    #[serde(rename = "firstPageSyncedAt")]
    first_page_synced_at: i64,
    #[serde(rename = "fullSyncedAt")]
    full_synced_at: i64,
    repos: Vec<GitHubRepository>,
}

#[derive(Serialize, Deserialize)]
struct PersistedStateEntry {
    state: String,
    #[serde(rename = "expiresAt")]
    expires_at: i64,
}

#[derive(Serialize, Deserialize)]
struct PersistedListsCache {
    key: String,
    #[serde(rename = "fetchedAt")]
    fetched_at: i64,
    #[serde(rename = "expiresAt")]
    expires_at: i64,
    #[serde(rename = "viewerLogin")]
    viewer_login: String,
    lists: Vec<GitHubUserList>,
}

#[derive(Default)]
struct GithubCache {
    viewer: HashMap<String, CacheEntry<GitHubViewer>>,
    issues: HashMap<String, CacheEntry<MyIssuesResult>>,
    notifications: HashMap<String, CacheEntry<Vec<GitHubNotification>>>,
    starred: HashMap<String, StarredCacheRecord>,
    user_repos: HashMap<String, UserReposCacheRecord>,
    lists: HashMap<String, CacheEntry<StarListsResult>>,
    list_items: HashMap<String, CacheEntry<Vec<GitHubRepository>>>,
    subject_states: HashMap<String, CacheEntry<String>>,
    media_files: HashMap<String, String>,
}

static CACHE: OnceLock<Mutex<GithubCache>> = OnceLock::new();

fn lock_cache() -> std::sync::MutexGuard<'static, GithubCache> {
    CACHE
        .get_or_init(|| Mutex::new(GithubCache::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                out.push('%');
                out.push(char::from_digit((b >> 4) as u32, 16).unwrap().to_ascii_uppercase());
                out.push(char::from_digit((b & 0xf) as u32, 16).unwrap().to_ascii_uppercase());
            }
        }
    }
    out
}

fn build_fetch_option(token: &str, method: &str, url: impl Into<String>, body: Option<String>) -> HttpFetchOption {
    let mut opt = HttpFetchOption::new(url)
        .method(method)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", USER_AGENT)
        .timeout_ms(15_000)
        .max_response_bytes(10 * 1024 * 1024);
    if let Some(b) = body {
        opt = opt
            .header("Content-Type", "application/json")
            .body(b);
    }
    opt
}

fn parse_github_error(res: &HttpFetchResult) -> String {
    if !res.success {
        return if res.err_msg.is_empty() {
            "GitHub request failed".to_string()
        } else {
            res.err_msg.clone()
        };
    }
    if let Ok(val) = serde_json::from_str::<Value>(&res.body) {
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return format!("GitHub API ({}): {msg}", res.status_code);
        }
    }
    format!("GitHub API returned HTTP {}", res.status_code)
}

fn fetch_json_optional<T: DeserializeOwned>(
    ctx: &Context,
    api: &WoxApi,
    opt: HttpFetchOption,
) -> Result<Option<(T, HashMap<String, String>)>, String> {
    let res = api.http_fetch(ctx, opt);
    if res.success && (res.status_code == 404 || res.status_code == 410) {
        return Ok(None);
    }
    if !res.success || res.status_code < 200 || res.status_code >= 300 {
        return Err(parse_github_error(&res));
    }
    let parsed: T = serde_json::from_str(&res.body)
        .map_err(|e| format!("failed to parse GitHub response: {e}"))?;
    Ok(Some((parsed, res.headers)))
}

fn fetch_json<T: DeserializeOwned>(
    ctx: &Context,
    api: &WoxApi,
    opt: HttpFetchOption,
) -> Result<(T, HashMap<String, String>), String> {
    let res = api.http_fetch(ctx, opt);
    if !res.success || res.status_code < 200 || res.status_code >= 300 {
        return Err(parse_github_error(&res));
    }
    let parsed: T = serde_json::from_str(&res.body)
        .map_err(|e| format!("failed to parse GitHub response: {e}"))?;
    Ok((parsed, res.headers))
}

fn fetch_empty(ctx: &Context, api: &WoxApi, opt: HttpFetchOption) -> Result<(), String> {
    let res = api.http_fetch(ctx, opt);
    if !res.success || res.status_code < 200 || res.status_code >= 300 {
        return Err(parse_github_error(&res));
    }
    Ok(())
}

fn ensure_starred_schema(ctx: &Context, api: &WoxApi) -> Result<(), String> {
    let res = api.db_exec(
        ctx,
        DbExecOption::batch(
            CACHE_DB,
            vec![
                DbStatement::new(
                    "CREATE TABLE IF NOT EXISTS starred_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                    vec![],
                ),
                DbStatement::new(
                    "CREATE TABLE IF NOT EXISTS starred_repos (
                        ord INTEGER NOT NULL,
                        id INTEGER PRIMARY KEY,
                        cache_key TEXT NOT NULL,
                        name TEXT NOT NULL,
                        full_name TEXT NOT NULL,
                        description TEXT NOT NULL,
                        language TEXT NOT NULL,
                        stargazers_count INTEGER NOT NULL,
                        html_url TEXT NOT NULL,
                        starred_at TEXT NOT NULL,
                        owner_login TEXT NOT NULL,
                        owner_avatar TEXT NOT NULL
                    )",
                    vec![],
                ),
            ],
        )
        .scope(DbScope::Cache),
    );
    if !res.success {
        return Err(res.err_msg);
    }
    Ok(())
}

pub fn init_github_caches(ctx: &Context, api: &WoxApi) {
    let now = now_ms();

    let state_res = api.read_cache(ctx, ReadCacheOption::new(SUBJECT_STATE_CACHE_KEY));
    if state_res.success && state_res.found {
        if let Ok(map) = serde_json::from_str::<HashMap<String, PersistedStateEntry>>(&state_res.data)
        {
            let mut guard = lock_cache();
            for (url, entry) in map {
                if entry.expires_at > now && !entry.state.is_empty() {
                    guard.subject_states.insert(
                        url,
                        CacheEntry {
                            value: entry.state,
                            expires_at: entry.expires_at,
                        },
                    );
                }
            }
        }
    }

    let lists_res = api.read_cache(ctx, ReadCacheOption::new(STAR_LISTS_CACHE_KEY));
    if lists_res.success && lists_res.found {
        if let Ok(data) = serde_json::from_str::<PersistedListsCache>(&lists_res.data) {
            if now - data.fetched_at <= STARRED_STALE_MAX_AGE_MS && !data.viewer_login.is_empty() {
                let mut guard = lock_cache();
                guard.lists.insert(
                    data.key,
                    CacheEntry {
                        expires_at: data.expires_at,
                        value: StarListsResult {
                            viewer_login: data.viewer_login,
                            lists: data.lists,
                        },
                    },
                );
            }
        }
    }

    let user_repos_res = api.read_cache(ctx, ReadCacheOption::new(USER_REPOS_CACHE_KEY));
    if user_repos_res.success && user_repos_res.found {
        if let Ok(data) = serde_json::from_str::<PersistedUserReposCache>(&user_repos_res.data) {
            if !data.key.is_empty() && now - data.fetched_at <= STARRED_STALE_MAX_AGE_MS {
                lock_cache().user_repos.insert(
                    data.key,
                    UserReposCacheRecord {
                        repos: data.repos,
                        first_page_synced_at: if data.first_page_synced_at > 0 {
                            data.first_page_synced_at
                        } else {
                            data.fetched_at
                        },
                        full_synced_at: data.full_synced_at,
                    },
                );
            }
        }
    }

    if let Err(err) = ensure_starred_schema(ctx, api) {
        api.log(ctx, LogLevel::Warning, format!("GitHub SQLite cache init failed: {err}"));
        return;
    }

    let meta_res = api.db_query(
        ctx,
        DbQueryOption::new(CACHE_DB, "SELECT key, value FROM starred_meta").scope(DbScope::Cache),
    );
    if meta_res.success {
        let mut cache_key = String::new();
        let mut fetched_at = 0i64;
        let mut first_page = 0i64;
        let mut full_synced = 0i64;
        for row in meta_res.rows {
            let k = row.first().and_then(|v| v.as_str()).unwrap_or_default();
            let v = row.get(1).and_then(|v| v.as_str()).unwrap_or_default();
            match k {
                "cache_key" => cache_key = v.to_string(),
                "fetched_at" => fetched_at = v.parse().unwrap_or(0),
                "first_page_synced_at" => first_page = v.parse().unwrap_or(0),
                "full_synced_at" => full_synced = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        if !cache_key.is_empty() && now - fetched_at <= STARRED_STALE_MAX_AGE_MS {
            let repos_res = api.db_query(
                ctx,
                DbQueryOption::new(
                    CACHE_DB,
                    "SELECT id, name, full_name, description, language, stargazers_count, html_url, starred_at, owner_login, owner_avatar
                     FROM starred_repos WHERE cache_key = ? ORDER BY ord ASC",
                )
                .args(vec![json!(cache_key)])
                .scope(DbScope::Cache),
            );
            if repos_res.success {
                let mut repos = Vec::with_capacity(repos_res.rows.len());
                for row in repos_res.rows {
                    let login = row.get(8).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let avatar = row.get(9).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let desc = row.get(3).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let lang = row.get(4).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    let starred_at = row.get(7).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                    repos.push(GitHubRepository {
                        id: row.first().and_then(|v| v.as_i64()).unwrap_or(0),
                        name: row.get(1).and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                        full_name: row.get(2).and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                        description: if desc.is_empty() { None } else { Some(desc) },
                        language: if lang.is_empty() { None } else { Some(lang) },
                        stargazers_count: row.get(5).and_then(|v| v.as_i64()).unwrap_or(0),
                        html_url: row.get(6).and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                        starred_at: if starred_at.is_empty() { None } else { Some(starred_at) },
                        owner: if login.is_empty() {
                            None
                        } else {
                            Some(GitHubUser {
                                login,
                                avatar_url: avatar,
                            })
                        },
                        ..Default::default()
                    });
                }
                let mut guard = lock_cache();
                guard.starred.insert(
                    cache_key,
                    StarredCacheRecord {
                        repos,
                        first_page_synced_at: if first_page > 0 { first_page } else { fetched_at },
                        full_synced_at: full_synced,
                    },
                );
            }
        }
    }
}

fn persist_subject_states(ctx: &Context, api: &WoxApi) {
    let now = now_ms();
    let snapshot: HashMap<String, PersistedStateEntry> = {
        let mut guard = lock_cache();
        guard.subject_states.retain(|_, v| v.expires_at > now);
        guard
            .subject_states
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    PersistedStateEntry {
                        state: v.value.clone(),
                        expires_at: v.expires_at,
                    },
                )
            })
            .collect()
    };
    if let Ok(encoded) = serde_json::to_string(&snapshot) {
        api.write_cache(ctx, WriteCacheOption::new(SUBJECT_STATE_CACHE_KEY, encoded));
    }
}

fn persist_starred_to_db(ctx: &Context, api: &WoxApi, cache_key: &str, record: &StarredCacheRecord) {
    if ensure_starred_schema(ctx, api).is_err() {
        return;
    }
    let now = now_ms();
    let clear_res = api.db_exec(
        ctx,
        DbExecOption::batch(
            CACHE_DB,
            vec![
                DbStatement::new("DELETE FROM starred_repos", vec![]),
                DbStatement::new(
                    "INSERT OR REPLACE INTO starred_meta (key, value) VALUES ('cache_key', ?)",
                    vec![json!(cache_key)],
                ),
                DbStatement::new(
                    "INSERT OR REPLACE INTO starred_meta (key, value) VALUES ('fetched_at', ?)",
                    vec![json!(now.to_string())],
                ),
                DbStatement::new(
                    "INSERT OR REPLACE INTO starred_meta (key, value) VALUES ('first_page_synced_at', ?)",
                    vec![json!(record.first_page_synced_at.to_string())],
                ),
                DbStatement::new(
                    "INSERT OR REPLACE INTO starred_meta (key, value) VALUES ('full_synced_at', ?)",
                    vec![json!(record.full_synced_at.to_string())],
                ),
            ],
        )
        .scope(DbScope::Cache),
    );
    if !clear_res.success {
        return;
    }

    for (chunk_idx, chunk) in record.repos.chunks(250).enumerate() {
        let base = chunk_idx * 250;
        let rows_args: Vec<Vec<Value>> = chunk
            .iter()
            .enumerate()
            .map(|(i, repo)| {
                vec![
                    json!((base + i) as i64),
                    json!(repo.id),
                    json!(cache_key),
                    json!(repo.name),
                    json!(repo.full_name),
                    json!(repo.description.as_deref().unwrap_or_default()),
                    json!(repo.language.as_deref().unwrap_or_default()),
                    json!(repo.stargazers_count),
                    json!(repo.html_url),
                    json!(repo.starred_at.as_deref().unwrap_or_default()),
                    json!(repo.owner.as_ref().map(|o| o.login.as_str()).unwrap_or_default()),
                    json!(repo.owner.as_ref().map(|o| o.avatar_url.as_str()).unwrap_or_default()),
                ]
            })
            .collect();
        let _ = api.db_exec(
            ctx,
            DbExecOption::batch(
                CACHE_DB,
                vec![DbStatement::with_rows(
                    "INSERT OR REPLACE INTO starred_repos (
                        ord, id, cache_key, name, full_name, description, language,
                        stargazers_count, html_url, starred_at, owner_login, owner_avatar
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    rows_args,
                )],
            )
            .scope(DbScope::Cache),
        );
    }
}

pub fn invalidate_issue_caches() {
    lock_cache().issues.clear();
}

pub fn invalidate_notification_caches(ctx: &Context, api: &WoxApi) {
    {
        let mut guard = lock_cache();
        guard.notifications.clear();
        guard.subject_states.clear();
    }
    api.delete_cache(ctx, DeleteCacheOption::new(SUBJECT_STATE_CACHE_KEY));
}

pub fn invalidate_starred_caches(ctx: &Context, api: &WoxApi) {
    lock_cache().starred.clear();
    let _ = api.db_exec(
        ctx,
        DbExecOption::batch(
            CACHE_DB,
            vec![
                DbStatement::new("DELETE FROM starred_repos", vec![]),
                DbStatement::new("DELETE FROM starred_meta", vec![]),
            ],
        )
        .scope(DbScope::Cache),
    );
}

pub fn invalidate_user_list_caches(ctx: &Context, api: &WoxApi) {
    {
        let mut guard = lock_cache();
        guard.lists.clear();
        guard.list_items.clear();
    }
    api.delete_cache(ctx, DeleteCacheOption::new(STAR_LISTS_CACHE_KEY));
}

pub fn invalidate_user_repos_caches(ctx: &Context, api: &WoxApi) {
    lock_cache().user_repos.clear();
    api.delete_cache(ctx, DeleteCacheOption::new(USER_REPOS_CACHE_KEY));
}

pub fn get_issue_repository_full_name(issue: &GitHubIssue) -> String {
    issue
        .repository_url
        .strip_prefix("https://api.github.com/repos/")
        .unwrap_or(&issue.repository_url)
        .to_ascii_lowercase()
}

pub fn get_issue_assignee_logins(issue: &GitHubIssue) -> Vec<&str> {
    issue
        .assignees
        .iter()
        .map(|u| u.login.as_str())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn is_repository_allowed(full_name: &str, settings: &PluginSettings) -> bool {
    if settings.repository_filter_mode == RepositoryFilterMode::All
        || settings.repository_list.is_empty()
    {
        return true;
    }
    let lower = full_name.to_ascii_lowercase();
    let listed = settings.repository_list.iter().any(|r| r == &lower);
    match settings.repository_filter_mode {
        RepositoryFilterMode::Include => listed,
        RepositoryFilterMode::Exclude => !listed,
        RepositoryFilterMode::All => true,
    }
}

pub fn compare_issues(left: &GitHubIssue, right: &GitHubIssue, sort: IssueSort) -> std::cmp::Ordering {
    let ts = |s: &str| parse_rfc3339_ms(s).unwrap_or(0);
    match sort {
        IssueSort::UpdatedAsc => ts(&left.updated_at).cmp(&ts(&right.updated_at)),
        IssueSort::CreatedDesc => ts(&right.created_at).cmp(&ts(&left.created_at)),
        IssueSort::CreatedAsc => ts(&left.created_at).cmp(&ts(&right.created_at)),
        IssueSort::CommentsDesc => right.comments.cmp(&left.comments),
        IssueSort::CommentsAsc => left.comments.cmp(&right.comments),
        IssueSort::UpdatedDesc => ts(&right.updated_at).cmp(&ts(&left.updated_at)),
    }
}

pub fn compare_starred_repos(
    left: &GitHubRepository,
    right: &GitHubRepository,
    sort: StarredSort,
) -> std::cmp::Ordering {
    match sort {
        StarredSort::StarsDesc => right.stargazers_count.cmp(&left.stargazers_count),
        StarredSort::StarredDesc => {
            let l = left.starred_at.as_deref().and_then(parse_rfc3339_ms).unwrap_or(0);
            let r = right.starred_at.as_deref().and_then(parse_rfc3339_ms).unwrap_or(0);
            r.cmp(&l)
        }
    }
}

pub fn compare_user_repos(
    left: &GitHubRepository,
    right: &GitHubRepository,
    sort: RepoSort,
) -> std::cmp::Ordering {
    let ts = |opt: Option<&str>| opt.and_then(parse_rfc3339_ms).unwrap_or(0);
    match sort {
        RepoSort::PushedDesc => ts(right.pushed_at.as_deref())
            .cmp(&ts(left.pushed_at.as_deref()))
            .then_with(|| ts(right.updated_at.as_deref()).cmp(&ts(left.updated_at.as_deref())))
            .then_with(|| left.full_name.to_ascii_lowercase().cmp(&right.full_name.to_ascii_lowercase())),
        RepoSort::UpdatedDesc => ts(right.updated_at.as_deref())
            .cmp(&ts(left.updated_at.as_deref()))
            .then_with(|| left.full_name.to_ascii_lowercase().cmp(&right.full_name.to_ascii_lowercase())),
        RepoSort::StarsDesc => right
            .stargazers_count
            .cmp(&left.stargazers_count)
            .then_with(|| left.full_name.to_ascii_lowercase().cmp(&right.full_name.to_ascii_lowercase())),
        RepoSort::NameAsc => left
            .full_name
            .to_ascii_lowercase()
            .cmp(&right.full_name.to_ascii_lowercase()),
    }
}

pub fn get_viewer(ctx: &Context, api: &WoxApi, token: &str) -> Result<GitHubViewer, String> {
    let now = now_ms();
    if let Some(entry) = lock_cache().viewer.get(token) {
        if entry.expires_at > now {
            return Ok(entry.value.clone());
        }
    }
    let (viewer, _) = fetch_json::<GitHubViewer>(
        ctx,
        api,
        build_fetch_option(token, "GET", format!("{API_BASE}/user"), None),
    )?;
    lock_cache().viewer.insert(
        token.to_string(),
        CacheEntry {
            expires_at: now + VIEWER_CACHE_TTL_MS,
            value: viewer.clone(),
        },
    );
    Ok(viewer)
}

#[derive(Deserialize)]
struct SearchIssuesResponse {
    #[serde(default)]
    items: Vec<GitHubIssue>,
}

fn dedupe_issues(issues: Vec<GitHubIssue>) -> Vec<GitHubIssue> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(issues.len());
    for issue in issues {
        if seen.insert(issue.id) {
            out.push(issue);
        }
    }
    out
}

fn is_issue_created_within_days(issue: &GitHubIssue, days: i64, now: i64) -> bool {
    parse_rfc3339_ms(&issue.created_at)
        .map(|ts| now - ts <= days * DAY_MS)
        .unwrap_or(false)
}

fn build_mentioned_issues_query(
    viewer_login: &str,
    created_since: &str,
    exclude_author: bool,
    exclude_assignee: bool,
) -> String {
    let mut query = format!("is:issue mentions:{viewer_login} archived:false is:open {created_since}");
    if exclude_author {
        query.push_str(&format!(" -author:{viewer_login}"));
    }
    if exclude_assignee {
        query.push_str(&format!(" -assignee:{viewer_login}"));
    }
    query
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IssueDef {
    group: &'static str,
    group_score: i64,
    query: String,
    recently_closed: bool,
    wave: u8,
}

fn build_issue_defs(
    viewer_login: &str,
    settings: &PluginSettings,
    created_since: &str,
    updated_since: &str,
    include_closed: bool,
) -> Vec<IssueDef> {
    let mut defs = Vec::new();
    if settings.show_created {
        defs.push(IssueDef {
            group: "Created",
            group_score: 400,
            query: format!("is:issue author:{viewer_login} archived:false is:open {created_since}"),
            recently_closed: false,
            wave: 1,
        });
    }
    if settings.show_assigned {
        defs.push(IssueDef {
            group: "Assigned",
            group_score: 300,
            query: format!("is:issue assignee:{viewer_login} archived:false is:open {created_since}"),
            recently_closed: false,
            wave: 1,
        });
    }
    if settings.show_mentioned {
        defs.push(IssueDef {
            group: "Mentioned",
            group_score: 200,
            query: build_mentioned_issues_query(
                viewer_login,
                created_since,
                settings.show_created,
                settings.show_assigned,
            ),
            recently_closed: false,
            wave: 2,
        });
    }
    if include_closed && settings.show_recently_closed {
        if settings.show_created {
            defs.push(IssueDef {
                group: "Recently Closed",
                group_score: 100,
                query: format!("is:issue author:{viewer_login} archived:false is:closed {updated_since}"),
                recently_closed: true,
                wave: 3,
            });
        }
        if settings.show_assigned {
            defs.push(IssueDef {
                group: "Recently Closed",
                group_score: 100,
                query: format!("is:issue assignee:{viewer_login} archived:false is:closed {updated_since}"),
                recently_closed: true,
                wave: 3,
            });
        }
        if settings.show_mentioned {
            defs.push(IssueDef {
                group: "Recently Closed",
                group_score: 100,
                query: format!("is:issue mentions:{viewer_login} archived:false is:closed {updated_since}"),
                recently_closed: true,
                wave: 3,
            });
        }
    }
    defs
}

fn assemble_issue_sections(
    defs: &[IssueDef],
    per_def: &[Vec<GitHubIssue>],
    issue_sort: IssueSort,
    number_of_results: usize,
    now: i64,
) -> Vec<IssueSection> {
    let mut sections = Vec::new();
    let mut recent_issues = Vec::new();
    for (idx, def) in defs.iter().enumerate() {
        let mut items = dedupe_issues(per_def.get(idx).cloned().unwrap_or_default());
        items.sort_by(|a, b| compare_issues(a, b, issue_sort));
        items.truncate(number_of_results);
        if !def.recently_closed {
            items.retain(|issue| is_issue_created_within_days(issue, MAX_OPEN_ISSUE_AGE_DAYS, now));
            if !items.is_empty() {
                sections.push(IssueSection {
                    group: def.group.to_string(),
                    group_score: def.group_score,
                    issues: items,
                });
            }
        } else {
            recent_issues.extend(items);
        }
    }

    let mut recent_deduped = dedupe_issues(recent_issues);
    recent_deduped.sort_by(|a, b| compare_issues(a, b, issue_sort));
    recent_deduped.truncate(number_of_results);
    if !recent_deduped.is_empty() {
        sections.push(IssueSection {
            group: "Recently Closed".to_string(),
            group_score: 100,
            issues: recent_deduped,
        });
    }
    sections
}

pub fn get_my_issues(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<MyIssuesResult, String> {
    get_my_issues_streaming(ctx, api, settings, true, |_, _| {})
}

pub fn get_my_issues_streaming<F>(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    include_closed: bool,
    mut on_progress: F,
) -> Result<MyIssuesResult, String>
where
    F: FnMut(&str, &[IssueSection]),
{
    let now = now_ms();
    let created_since_date = format_date_days_ago(MAX_OPEN_ISSUE_AGE_DAYS, now);
    let make_cache_key = |ic: bool| {
        json!({
            "token": settings.personal_access_token,
            "sort": settings.issue_sort.as_str(),
            "c": settings.show_created,
            "a": settings.show_assigned,
            "m": settings.show_mentioned,
            "rc": settings.show_recently_closed,
            "rfm": format!("{:?}", settings.repository_filter_mode),
            "rl": settings.repository_list,
            "n": settings.number_of_results,
            "d": created_since_date,
            "ic": ic,
        })
        .to_string()
    };
    let cache_key = make_cache_key(include_closed);

    {
        let guard = lock_cache();
        if let Some(entry) = guard.issues.get(&cache_key) {
            if entry.expires_at > now {
                return Ok(entry.value.clone());
            }
        }
        if !include_closed {
            let full_key = make_cache_key(true);
            if let Some(entry) = guard.issues.get(&full_key) {
                if entry.expires_at > now {
                    return Ok(entry.value.clone());
                }
            }
        }
    }

    let viewer = get_viewer(ctx, api, &settings.personal_access_token)?;
    let created_since = format!("created:>={created_since_date}");
    let updated_since = format!("updated:>={}", format_date_days_ago(60, now));
    let defs = build_issue_defs(
        &viewer.login,
        settings,
        &created_since,
        &updated_since,
        include_closed,
    );

    if defs.is_empty() {
        return Ok(MyIssuesResult {
            sections: Vec::new(),
            viewer_login: viewer.login,
        });
    }

    let (sort_param, order_param) = settings.issue_sort.api_params();
    let mut per_def: Vec<Vec<GitHubIssue>> = vec![Vec::new(); defs.len()];
    let mut canceled = false;

    for wave in [1u8, 2u8, 3u8] {
        let mut wave_requests: Vec<(usize, HttpFetchOption)> = Vec::new();
        for (idx, def) in defs.iter().enumerate() {
            if def.wave != wave {
                continue;
            }
            let scoped_queries: Vec<String> =
                if settings.repository_filter_mode == RepositoryFilterMode::Include
                    && !settings.repository_list.is_empty()
                {
                    settings
                        .repository_list
                        .iter()
                        .map(|r| format!("{} repo:{r}", def.query))
                        .collect()
                } else {
                    vec![def.query.clone()]
                };
            for q in scoped_queries {
                let url = format!(
                    "{API_BASE}/search/issues?q={}&per_page={}&sort={sort_param}&order={order_param}",
                    percent_encode(&q),
                    settings.number_of_results
                );
                wave_requests.push((
                    idx,
                    build_fetch_option(&settings.personal_access_token, "GET", url, None),
                ));
            }
        }

        if wave_requests.is_empty() {
            continue;
        }

        for chunk in wave_requests.chunks(ISSUE_SEARCH_BATCH_SIZE) {
            if ctx.is_canceled() {
                canceled = true;
                break;
            }
            let reqs: Vec<HttpFetchOption> = chunk.iter().map(|(_, opt)| opt.clone()).collect();
            let mut batch_opt = HttpFetchBatchOption::new(reqs);
            batch_opt.max_concurrency = ISSUE_SEARCH_BATCH_SIZE as i32;
            let batch = api.http_fetch_batch(ctx, batch_opt);
            if !batch.success {
                return Err(batch.err_msg);
            }

            let mut chunk_added = false;
            for (i, res) in batch.results.iter().enumerate() {
                if !res.success || res.status_code < 200 || res.status_code >= 300 {
                    return Err(parse_github_error(res));
                }
                let parsed: SearchIssuesResponse = serde_json::from_str(&res.body)
                    .map_err(|e| format!("failed to parse GitHub issues response: {e}"))?;
                let def_idx = chunk[i].0;
                let before_len = per_def[def_idx].len();
                per_def[def_idx].extend(
                    parsed
                        .items
                        .into_iter()
                        .filter(|item| item.pull_request.is_none())
                        .filter(|item| {
                            is_repository_allowed(&get_issue_repository_full_name(item), settings)
                        }),
                );
                if per_def[def_idx].len() > before_len {
                    chunk_added = true;
                }
            }

            if chunk_added && !ctx.is_canceled() {
                let partial_sections = assemble_issue_sections(
                    &defs,
                    &per_def,
                    settings.issue_sort,
                    settings.number_of_results,
                    now,
                );
                if !partial_sections.is_empty() {
                    on_progress(&viewer.login, &partial_sections);
                }
            }
        }

        if canceled {
            break;
        }
    }

    let sections = assemble_issue_sections(
        &defs,
        &per_def,
        settings.issue_sort,
        settings.number_of_results,
        now,
    );

    let out = MyIssuesResult {
        sections,
        viewer_login: viewer.login,
    };
    if !canceled && !ctx.is_canceled() {
        lock_cache().issues.insert(
            cache_key,
            CacheEntry {
                expires_at: now + ISSUE_CACHE_TTL_MS,
                value: out.clone(),
            },
        );
    }
    Ok(out)
}

pub fn get_issue_by_ref(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    owner: &str,
    repo: &str,
    number: i64,
) -> Result<GitHubIssue, String> {
    let url = format!("{API_BASE}/repos/{owner}/{repo}/issues/{number}");
    if let Ok((issue, _)) = fetch_json::<GitHubIssue>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", &url, None),
    ) {
        if issue.body.as_deref().map(|b| !b.is_empty()).unwrap_or(false) {
            return Ok(issue);
        }
    }

    if let Ok(cached) = get_my_issues(ctx, api, settings) {
        let full_name = format!("{owner}/{repo}").to_ascii_lowercase();
        for section in cached.sections {
            if let Some(found) = section.issues.into_iter().find(|i| {
                get_issue_repository_full_name(i) == full_name
                    && i.number == number
                    && i.body.as_deref().map(|b| !b.is_empty()).unwrap_or(false)
            }) {
                return Ok(found);
            }
        }
    }

    let (issue, _) = fetch_json::<GitHubIssue>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", url, None),
    )?;
    Ok(issue)
}

pub fn list_issue_comments(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    owner: &str,
    repo: &str,
    number: i64,
) -> Vec<GitHubIssueComment> {
    let url = format!(
        "{API_BASE}/repos/{owner}/{repo}/issues/{number}/comments?per_page={ISSUE_COMMENT_PAGE_SIZE}"
    );
    fetch_json::<Vec<GitHubIssueComment>>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", url, None),
    )
    .map(|(comments, _)| comments)
    .unwrap_or_default()
}

fn subject_state_ttl(updated_at: &str, state: &str, now: i64) -> i64 {
    let age_ms = parse_rfc3339_ms(updated_at)
        .map(|ts| (now - ts).max(0))
        .unwrap_or(0);
    let base_ttl = if age_ms < 60 * 60 * 1000 {
        60 * 1000
    } else if age_ms < DAY_MS {
        5 * 60 * 1000
    } else if age_ms < 7 * DAY_MS {
        15 * 60 * 1000
    } else if age_ms < 30 * DAY_MS {
        60 * 60 * 1000
    } else {
        6 * 60 * 60 * 1000
    };
    if matches!(state, "closed" | "not_planned" | "merged") {
        base_ttl * 10
    } else {
        base_ttl
    }
}

pub fn get_subject_state(url: Option<&str>) -> Option<String> {
    let url = url?.trim();
    if url.is_empty() {
        return None;
    }
    let now = now_ms();
    let guard = lock_cache();
    let entry = guard.subject_states.get(url)?;
    if entry.expires_at > now {
        Some(entry.value.clone())
    } else {
        None
    }
}

pub fn list_notifications(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<Vec<GitHubNotification>, String> {
    notification_page(ctx, api, settings, false)
}

// The widget needs unread threads even when the most recent page of all activity is already read.
pub(crate) fn notification_page(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    unread_only: bool,
) -> Result<Vec<GitHubNotification>, String> {
    let now = now_ms();
    let cache_key = json!({
        "token": settings.personal_access_token,
        "n": settings.number_of_results,
        "unread": unread_only,
    })
    .to_string();

    if let Some(entry) = lock_cache().notifications.get(&cache_key) {
        if entry.expires_at > now {
            return Ok(entry.value.clone());
        }
    }

    let per_page = settings.number_of_results.clamp(1, 100);
    let url = format!(
        "{API_BASE}/notifications?all={}&per_page={per_page}",
        !unread_only
    );
    let (notifications, _) = fetch_json::<Vec<GitHubNotification>>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", url, None),
    )?;

    // Batch-fetch uncached subject states for Issue / PullRequest items.
    let mut to_fetch = Vec::new();
    if !unread_only {
        let guard = lock_cache();
        for n in &notifications {
            if matches!(n.subject.subject_type.as_str(), "Issue" | "PullRequest") {
                if let Some(subj_url) = n.subject.url.as_deref() {
                    if subj_url.starts_with("https://api.github.com/")
                        && !guard
                            .subject_states
                            .get(subj_url)
                            .map(|e| e.expires_at > now)
                            .unwrap_or(false)
                    {
                        to_fetch.push((
                            subj_url.to_string(),
                            n.subject.subject_type.clone(),
                            n.updated_at.clone(),
                        ));
                    }
                }
            }
        }
    }

    if !to_fetch.is_empty() {
        let reqs: Vec<HttpFetchOption> = to_fetch
            .iter()
            .map(|(u, _, _)| build_fetch_option(&settings.personal_access_token, "GET", u, None))
            .collect();
        let batch = api.http_fetch_batch(ctx, HttpFetchBatchOption::new(reqs));
        if batch.success {
            let mut updated = false;
            {
                let mut guard = lock_cache();
                for (i, res) in batch.results.iter().enumerate() {
                    if res.success && (200..300).contains(&res.status_code) {
                        if let Ok(val) = serde_json::from_str::<Value>(&res.body) {
                            let (ref subj_url, ref subj_type, ref updated_at) = to_fetch[i];
                            if let Some(state) =
                                get_notification_subject_state_from_api_data(subj_type, &val)
                            {
                                let ttl = subject_state_ttl(updated_at, &state, now);
                                guard.subject_states.insert(
                                    subj_url.clone(),
                                    CacheEntry {
                                        expires_at: now + ttl,
                                        value: state,
                                    },
                                );
                                updated = true;
                            }
                        }
                    }
                }
            }
            if updated {
                persist_subject_states(ctx, api);
            }
        }
    }

    lock_cache().notifications.insert(
        cache_key,
        CacheEntry {
            expires_at: now + NOTIFICATION_CACHE_TTL_MS,
            value: notifications.clone(),
        },
    );
    Ok(notifications)
}

#[derive(Deserialize)]
struct StarredItemWrapper {
    #[serde(default)]
    starred_at: Option<String>,
    #[serde(default)]
    repo: Option<GitHubRepository>,
}

fn parse_link_header(link: &str) -> (bool, Option<usize>) {
    let mut has_next = false;
    let mut last_page = None;
    for part in link.split(',') {
        let Some((url_part, params)) = part.split_once(';') else {
            continue;
        };
        let is_next = params.contains("rel=\"next\"") || params.contains("rel=next");
        let is_last = params.contains("rel=\"last\"") || params.contains("rel=last");
        if is_next {
            has_next = true;
        }
        if is_last {
            let trimmed = url_part.trim().trim_start_matches('<').trim_end_matches('>');
            if let Some((_, query)) = trimmed.split_once('?') {
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        if k == "page" {
                            if let Ok(n) = v.parse::<usize>() {
                                if n > 0 {
                                    last_page = Some(n);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    (has_next, last_page)
}

fn link_meta_from_headers(headers: &HashMap<String, String>) -> (bool, Option<usize>) {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("link"))
        .map(|(_, v)| parse_link_header(v))
        .unwrap_or((false, None))
}

fn dedupe_repos(repos: Vec<GitHubRepository>) -> Vec<GitHubRepository> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(repos.len());
    for repo in repos {
        if repo.id == 0 || seen.insert(repo.id) {
            out.push(repo);
        }
    }
    out
}

fn parse_starred_items(items: Vec<Value>) -> Vec<GitHubRepository> {
    let mut repos = Vec::with_capacity(items.len());
    for item in items {
        if let Ok(wrapped) = serde_json::from_value::<StarredItemWrapper>(item.clone()) {
            if let Some(mut r) = wrapped.repo {
                r.starred_at = wrapped.starred_at;
                repos.push(r);
                continue;
            }
        }
        if let Ok(r) = serde_json::from_value::<GitHubRepository>(item) {
            repos.push(r);
        }
    }
    repos
}

fn build_starred_page_option(token: &str, page: usize) -> HttpFetchOption {
    let url = format!(
        "{API_BASE}/user/starred?sort=created&direction=desc&per_page={STARRED_PER_PAGE}&page={page}"
    );
    build_fetch_option(token, "GET", url, None)
        .header("Accept", "application/vnd.github.star+json")
}

fn fetch_starred_page_meta(
    ctx: &Context,
    api: &WoxApi,
    token: &str,
    page: usize,
) -> Result<(Vec<GitHubRepository>, bool, Option<usize>), String> {
    let (items, headers) = fetch_json::<Vec<Value>>(ctx, api, build_starred_page_option(token, page))?;
    let repos = parse_starred_items(items);
    let (has_next, last_page) = link_meta_from_headers(&headers);
    Ok((repos, has_next, last_page))
}

fn fetch_starred_pages_batch(
    ctx: &Context,
    api: &WoxApi,
    token: &str,
    pages: &[usize],
) -> Result<Vec<(Vec<GitHubRepository>, bool)>, String> {
    if pages.is_empty() {
        return Ok(Vec::new());
    }
    let reqs: Vec<HttpFetchOption> = pages
        .iter()
        .map(|&page| build_starred_page_option(token, page))
        .collect();
    let batch = api.http_fetch_batch(ctx, HttpFetchBatchOption::new(reqs));
    if !batch.success {
        return Err(batch.err_msg);
    }
    let mut out = Vec::with_capacity(batch.results.len());
    for res in &batch.results {
        if !res.success || res.status_code < 200 || res.status_code >= 300 {
            return Err(parse_github_error(res));
        }
        let items: Vec<Value> = serde_json::from_str(&res.body)
            .map_err(|e| format!("failed to parse GitHub starred response: {e}"))?;
        let (has_next, _) = link_meta_from_headers(&res.headers);
        out.push((parse_starred_items(items), has_next));
    }
    Ok(out)
}

fn merge_starred_first_page(
    existing: Vec<GitHubRepository>,
    page1: Vec<GitHubRepository>,
) -> Vec<GitHubRepository> {
    let page1_ids: HashSet<i64> = page1.iter().map(|r| r.id).collect();
    let mut out = page1;
    out.extend(existing.into_iter().filter(|r| !page1_ids.contains(&r.id)));
    out
}

pub fn list_starred_repos(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<Vec<GitHubRepository>, String> {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let now = now_ms();
    let cached = lock_cache().starred.get(&cache_key).cloned();

    if let Some(rec) = cached {
        let first_fresh = now - rec.first_page_synced_at < STARRED_FIRST_PAGE_TTL_MS;
        let full_fresh = now - rec.full_synced_at < STARRED_FULL_SYNC_TTL_MS;
        if full_fresh && first_fresh {
            return Ok(rec.repos);
        }
        if !first_fresh {
            if let Ok((page1, _, _)) =
                fetch_starred_page_meta(ctx, api, &settings.personal_access_token, 1)
            {
                let merged = merge_starred_first_page(rec.repos, page1);
                let updated = StarredCacheRecord {
                    repos: merged.clone(),
                    first_page_synced_at: now,
                    full_synced_at: rec.full_synced_at,
                };
                lock_cache().starred.insert(cache_key.clone(), updated.clone());
                persist_starred_to_db(ctx, api, &cache_key, &updated);
                return Ok(merged);
            }
        }
        return Ok(rec.repos);
    }

    let (page1, has_next, last_page) =
        fetch_starred_page_meta(ctx, api, &settings.personal_access_token, 1)?;
    if !has_next || page1.len() < STARRED_PER_PAGE {
        let repos = dedupe_repos(page1);
        let record = StarredCacheRecord {
            repos: repos.clone(),
            first_page_synced_at: now,
            full_synced_at: now,
        };
        lock_cache().starred.insert(cache_key.clone(), record.clone());
        persist_starred_to_db(ctx, api, &cache_key, &record);
        return Ok(repos);
    }

    let end_page = last_page
        .map(|l| l.min(STARRED_INITIAL_QUERY_MAX_PAGES))
        .unwrap_or(STARRED_INITIAL_QUERY_MAX_PAGES);
    let mut repos = page1;
    let mut completed = last_page
        .map(|l| l <= STARRED_INITIAL_QUERY_MAX_PAGES)
        .unwrap_or(false);

    if end_page >= 2 {
        let pages: Vec<usize> = (2..=end_page).collect();
        if let Ok(batch_pages) =
            fetch_starred_pages_batch(ctx, api, &settings.personal_access_token, &pages)
        {
            let mut last_batch_has_next = true;
            for (items, page_has_next) in batch_pages {
                let count = items.len();
                repos.extend(items);
                last_batch_has_next = page_has_next && count >= STARRED_PER_PAGE;
                if !last_batch_has_next {
                    break;
                }
            }
            if !last_batch_has_next {
                completed = true;
            }
        }
    }

    let repos = dedupe_repos(repos);
    let record = StarredCacheRecord {
        repos: repos.clone(),
        first_page_synced_at: now,
        full_synced_at: if completed { now } else { 0 },
    };
    lock_cache().starred.insert(cache_key.clone(), record.clone());
    persist_starred_to_db(ctx, api, &cache_key, &record);
    Ok(repos)
}

pub fn sync_starred_full(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    cache_key: &str,
) -> Result<Vec<GitHubRepository>, String> {
    let (page1, mut has_next, last_page) =
        fetch_starred_page_meta(ctx, api, &settings.personal_access_token, 1)?;
    let mut repos = page1;

    if has_next && repos.len() >= STARRED_PER_PAGE {
        if let Some(last) = last_page {
            let max_page = last.min(STARRED_MAX_PAGES);
            let remaining: Vec<usize> = (2..=max_page).collect();
            for chunk in remaining.chunks(STARRED_BATCH_CONCURRENCY) {
                let batch_pages =
                    fetch_starred_pages_batch(ctx, api, &settings.personal_access_token, chunk)?;
                let mut stop = false;
                for (items, page_has_next) in batch_pages {
                    let count = items.len();
                    repos.extend(items);
                    if count < STARRED_PER_PAGE || !page_has_next {
                        stop = true;
                        break;
                    }
                }
                if stop {
                    break;
                }
            }
        } else {
            let mut page = 2usize;
            while has_next && page <= STARRED_MAX_PAGES {
                let (items, page_has_next, _) =
                    fetch_starred_page_meta(ctx, api, &settings.personal_access_token, page)?;
                let count = items.len();
                repos.extend(items);
                has_next = page_has_next && count >= STARRED_PER_PAGE;
                page += 1;
            }
        }
    }

    let repos = dedupe_repos(repos);
    let now = now_ms();
    let record = StarredCacheRecord {
        repos: repos.clone(),
        first_page_synced_at: now,
        full_synced_at: now,
    };
    lock_cache()
        .starred
        .insert(cache_key.to_string(), record.clone());
    persist_starred_to_db(ctx, api, cache_key, &record);
    Ok(repos)
}

pub fn is_starred_fully_synced(settings: &PluginSettings) -> bool {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    lock_cache()
        .starred
        .get(&cache_key)
        .map(|rec| rec.full_synced_at > 0)
        .unwrap_or(false)
}

pub fn refresh_starred_repos_cache(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<(), String> {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let existing = lock_cache().starred.get(&cache_key).cloned();
    if let Some(rec) = existing {
        let (page1, _, _) =
            fetch_starred_page_meta(ctx, api, &settings.personal_access_token, 1)?;
        let merged = dedupe_repos(merge_starred_first_page(rec.repos, page1));
        let now = now_ms();
        let updated = StarredCacheRecord {
            repos: merged,
            first_page_synced_at: now,
            full_synced_at: 0,
        };
        lock_cache().starred.insert(cache_key.clone(), updated.clone());
        persist_starred_to_db(ctx, api, &cache_key, &updated);
    } else {
        invalidate_starred_caches(ctx, api);
    }
    Ok(())
}

pub fn sync_starred_if_stale(ctx: &Context, api: &WoxApi, settings: &PluginSettings) {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let now = now_ms();
    let state = lock_cache().starred.get(&cache_key).map(|rec| {
        (
            rec.full_synced_at == 0 || now - rec.full_synced_at >= STARRED_FULL_SYNC_TTL_MS,
            now - rec.first_page_synced_at >= STARRED_FIRST_PAGE_TTL_MS,
            rec.repos.clone(),
            rec.full_synced_at,
        )
    });
    match state {
        None | Some((true, _, _, _)) => {
            let _ = sync_starred_full(ctx, api, settings, &cache_key);
        }
        Some((false, true, existing, full_synced_at)) => {
            if let Ok((page1, _, _)) =
                fetch_starred_page_meta(ctx, api, &settings.personal_access_token, 1)
            {
                let merged = merge_starred_first_page(existing, page1);
                let updated = StarredCacheRecord {
                    repos: merged,
                    first_page_synced_at: now,
                    full_synced_at,
                };
                lock_cache().starred.insert(cache_key.clone(), updated.clone());
                persist_starred_to_db(ctx, api, &cache_key, &updated);
            }
        }
        _ => {}
    }
}

fn persist_user_repos_cache(
    ctx: &Context,
    api: &WoxApi,
    cache_key: &str,
    record: &UserReposCacheRecord,
) {
    let persisted = PersistedUserReposCache {
        key: cache_key.to_string(),
        fetched_at: now_ms(),
        first_page_synced_at: record.first_page_synced_at,
        full_synced_at: record.full_synced_at,
        repos: record.repos.clone(),
    };
    if let Ok(encoded) = serde_json::to_string(&persisted) {
        api.write_cache(ctx, WriteCacheOption::new(USER_REPOS_CACHE_KEY, encoded));
    }
}

fn build_user_repos_page_option(token: &str, page: usize) -> HttpFetchOption {
    let url = format!(
        "{API_BASE}/user/repos?affiliation=owner,collaborator,organization_member&sort=pushed&direction=desc&per_page={USER_REPOS_PER_PAGE}&page={page}"
    );
    build_fetch_option(token, "GET", url, None)
}

fn fetch_user_repos_page_meta(
    ctx: &Context,
    api: &WoxApi,
    token: &str,
    page: usize,
) -> Result<(Vec<GitHubRepository>, bool, Option<usize>), String> {
    let (repos, headers) =
        fetch_json::<Vec<GitHubRepository>>(ctx, api, build_user_repos_page_option(token, page))?;
    let (has_next, last_page) = link_meta_from_headers(&headers);
    Ok((repos, has_next, last_page))
}

fn fetch_user_repos_pages_batch(
    ctx: &Context,
    api: &WoxApi,
    token: &str,
    pages: &[usize],
) -> Result<Vec<(Vec<GitHubRepository>, bool)>, String> {
    if pages.is_empty() {
        return Ok(Vec::new());
    }
    let reqs: Vec<HttpFetchOption> = pages
        .iter()
        .map(|&page| build_user_repos_page_option(token, page))
        .collect();
    let batch = api.http_fetch_batch(ctx, HttpFetchBatchOption::new(reqs));
    if !batch.success {
        return Err(batch.err_msg);
    }
    let mut out = Vec::with_capacity(batch.results.len());
    for res in &batch.results {
        if !res.success || res.status_code < 200 || res.status_code >= 300 {
            return Err(parse_github_error(res));
        }
        let repos: Vec<GitHubRepository> = serde_json::from_str(&res.body)
            .map_err(|e| format!("failed to parse GitHub repositories response: {e}"))?;
        let (has_next, _) = link_meta_from_headers(&res.headers);
        out.push((repos, has_next));
    }
    Ok(out)
}

pub fn list_user_repos(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<Vec<GitHubRepository>, String> {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let now = now_ms();
    let cached = lock_cache().user_repos.get(&cache_key).cloned();

    if let Some(rec) = cached {
        let first_fresh = now - rec.first_page_synced_at < USER_REPOS_FIRST_PAGE_TTL_MS;
        let full_fresh = now - rec.full_synced_at < USER_REPOS_FULL_SYNC_TTL_MS;
        if full_fresh && first_fresh {
            return Ok(rec.repos);
        }
        if !first_fresh {
            if let Ok((page1, _, _)) =
                fetch_user_repos_page_meta(ctx, api, &settings.personal_access_token, 1)
            {
                let merged = dedupe_repos(merge_starred_first_page(rec.repos, page1));
                let updated = UserReposCacheRecord {
                    repos: merged.clone(),
                    first_page_synced_at: now,
                    full_synced_at: rec.full_synced_at,
                };
                lock_cache().user_repos.insert(cache_key.clone(), updated.clone());
                persist_user_repos_cache(ctx, api, &cache_key, &updated);
                return Ok(merged);
            }
        }
        return Ok(rec.repos);
    }

    let (page1, has_next, last_page) =
        fetch_user_repos_page_meta(ctx, api, &settings.personal_access_token, 1)?;
    if !has_next || page1.len() < USER_REPOS_PER_PAGE {
        let repos = dedupe_repos(page1);
        let record = UserReposCacheRecord {
            repos: repos.clone(),
            first_page_synced_at: now,
            full_synced_at: now,
        };
        lock_cache().user_repos.insert(cache_key.clone(), record.clone());
        persist_user_repos_cache(ctx, api, &cache_key, &record);
        return Ok(repos);
    }

    let end_page = last_page
        .map(|l| l.min(USER_REPOS_INITIAL_QUERY_MAX_PAGES))
        .unwrap_or(USER_REPOS_INITIAL_QUERY_MAX_PAGES);
    let mut repos = page1;
    let mut completed = last_page
        .map(|l| l <= USER_REPOS_INITIAL_QUERY_MAX_PAGES)
        .unwrap_or(false);

    if end_page >= 2 {
        let pages: Vec<usize> = (2..=end_page).collect();
        if let Ok(batch_pages) =
            fetch_user_repos_pages_batch(ctx, api, &settings.personal_access_token, &pages)
        {
            let mut last_batch_has_next = true;
            for (items, page_has_next) in batch_pages {
                let count = items.len();
                repos.extend(items);
                last_batch_has_next = page_has_next && count >= USER_REPOS_PER_PAGE;
                if !last_batch_has_next {
                    break;
                }
            }
            if !last_batch_has_next {
                completed = true;
            }
        }
    }

    let repos = dedupe_repos(repos);
    let record = UserReposCacheRecord {
        repos: repos.clone(),
        first_page_synced_at: now,
        full_synced_at: if completed { now } else { 0 },
    };
    lock_cache().user_repos.insert(cache_key.clone(), record.clone());
    persist_user_repos_cache(ctx, api, &cache_key, &record);
    Ok(repos)
}

pub fn sync_user_repos_full(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    cache_key: &str,
) -> Result<Vec<GitHubRepository>, String> {
    let (page1, mut has_next, last_page) =
        fetch_user_repos_page_meta(ctx, api, &settings.personal_access_token, 1)?;
    let mut repos = page1;

    if has_next && repos.len() >= USER_REPOS_PER_PAGE {
        if let Some(last) = last_page {
            let max_page = last.min(USER_REPOS_MAX_PAGES);
            let remaining: Vec<usize> = (2..=max_page).collect();
            for chunk in remaining.chunks(STARRED_BATCH_CONCURRENCY) {
                let batch_pages =
                    fetch_user_repos_pages_batch(ctx, api, &settings.personal_access_token, chunk)?;
                let mut stop = false;
                for (items, page_has_next) in batch_pages {
                    let count = items.len();
                    repos.extend(items);
                    if count < USER_REPOS_PER_PAGE || !page_has_next {
                        stop = true;
                        break;
                    }
                }
                if stop {
                    break;
                }
            }
        } else {
            let mut page = 2usize;
            while has_next && page <= USER_REPOS_MAX_PAGES {
                let (items, page_has_next, _) =
                    fetch_user_repos_page_meta(ctx, api, &settings.personal_access_token, page)?;
                let count = items.len();
                repos.extend(items);
                has_next = page_has_next && count >= USER_REPOS_PER_PAGE;
                page += 1;
            }
        }
    }

    let repos = dedupe_repos(repos);
    let now = now_ms();
    let record = UserReposCacheRecord {
        repos: repos.clone(),
        first_page_synced_at: now,
        full_synced_at: now,
    };
    lock_cache()
        .user_repos
        .insert(cache_key.to_string(), record.clone());
    persist_user_repos_cache(ctx, api, cache_key, &record);
    Ok(repos)
}

pub fn sync_user_repos_if_stale(ctx: &Context, api: &WoxApi, settings: &PluginSettings) {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let now = now_ms();
    let state = lock_cache().user_repos.get(&cache_key).map(|rec| {
        (
            rec.full_synced_at == 0 || now - rec.full_synced_at >= USER_REPOS_FULL_SYNC_TTL_MS,
            now - rec.first_page_synced_at >= USER_REPOS_FIRST_PAGE_TTL_MS,
            rec.repos.clone(),
            rec.full_synced_at,
        )
    });
    match state {
        None | Some((true, _, _, _)) => {
            let _ = sync_user_repos_full(ctx, api, settings, &cache_key);
        }
        Some((false, true, existing, full_synced_at)) => {
            if let Ok((page1, _, _)) =
                fetch_user_repos_page_meta(ctx, api, &settings.personal_access_token, 1)
            {
                let merged = dedupe_repos(merge_starred_first_page(existing, page1));
                let updated = UserReposCacheRecord {
                    repos: merged,
                    first_page_synced_at: now,
                    full_synced_at,
                };
                lock_cache().user_repos.insert(cache_key.clone(), updated.clone());
                persist_user_repos_cache(ctx, api, &cache_key, &updated);
            }
        }
        _ => {}
    }
}

pub fn refresh_user_repos_cache(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<(), String> {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let existing = lock_cache().user_repos.get(&cache_key).cloned();
    if let Some(rec) = existing {
        let (page1, _, _) =
            fetch_user_repos_page_meta(ctx, api, &settings.personal_access_token, 1)?;
        let merged = dedupe_repos(merge_starred_first_page(rec.repos, page1));
        let now = now_ms();
        let updated = UserReposCacheRecord {
            repos: merged,
            first_page_synced_at: now,
            full_synced_at: 0,
        };
        lock_cache().user_repos.insert(cache_key.clone(), updated.clone());
        persist_user_repos_cache(ctx, api, &cache_key, &updated);
    } else {
        invalidate_user_repos_caches(ctx, api);
    }
    Ok(())
}

#[derive(Deserialize)]
struct GraphQLResponse<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<Value>,
}

fn graphql_fetch<T: DeserializeOwned>(
    ctx: &Context,
    api: &WoxApi,
    token: &str,
    query: &str,
    variables: Value,
) -> Result<T, String> {
    let body = json!({ "query": query, "variables": variables }).to_string();
    let (resp, _) = fetch_json::<GraphQLResponse<T>>(
        ctx,
        api,
        build_fetch_option(token, "POST", format!("{API_BASE}/graphql"), Some(body)),
    )?;
    if let Some(first_err) = resp.errors.first() {
        let msg = first_err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("GraphQL error");
        return Err(msg.to_string());
    }
    resp.data
        .ok_or_else(|| "GitHub GraphQL returned empty data".to_string())
}

#[derive(Deserialize)]
struct GraphQLPageInfo {
    #[serde(rename = "hasNextPage", default)]
    has_next_page: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct GraphQLUserListItemsCount {
    #[serde(rename = "totalCount", default)]
    total_count: i64,
}

#[derive(Deserialize)]
struct GraphQLUserListNode {
    id: String,
    name: String,
    description: Option<String>,
    slug: String,
    #[serde(rename = "isPrivate", default)]
    is_private: bool,
    items: Option<GraphQLUserListItemsCount>,
}

#[derive(Deserialize)]
struct GraphQLListsConnection {
    #[serde(rename = "pageInfo")]
    page_info: Option<GraphQLPageInfo>,
    #[serde(default)]
    nodes: Vec<Option<GraphQLUserListNode>>,
}

#[derive(Deserialize)]
struct GraphQLViewerLists {
    #[serde(default)]
    login: String,
    lists: Option<GraphQLListsConnection>,
}

#[derive(Deserialize)]
struct StarListsQueryData {
    viewer: Option<GraphQLViewerLists>,
}

pub fn list_user_lists(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<StarListsResult, String> {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    let now = now_ms();
    if let Some(entry) = lock_cache().lists.get(&cache_key) {
        if entry.expires_at > now {
            return Ok(entry.value.clone());
        }
    }

    let query = r#"query StarLists($cursor: String) {
      viewer {
        login
        lists(first: 100, after: $cursor) {
          pageInfo { hasNextPage endCursor }
          nodes { id name description slug isPrivate items { totalCount } }
        }
      }
    }"#;

    let mut lists = Vec::new();
    let mut viewer_login = String::new();
    let mut cursor: Option<String> = None;

    loop {
        let vars = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let data: StarListsQueryData =
            graphql_fetch(ctx, api, &settings.personal_access_token, query, vars)?;
        if let Some(viewer) = data.viewer {
            if !viewer.login.is_empty() {
                viewer_login = viewer.login;
            }
            if let Some(conn) = viewer.lists {
                for node in conn.nodes.into_iter().flatten() {
                    lists.push(GitHubUserList {
                        id: node.id,
                        name: node.name,
                        description: node.description,
                        slug: node.slug,
                        is_private: node.is_private,
                        items_count: node.items.map(|i| i.total_count).unwrap_or(0),
                    });
                }
                match conn.page_info {
                    Some(pi) if pi.has_next_page && pi.end_cursor.is_some() => {
                        cursor = pi.end_cursor;
                    }
                    _ => break,
                }
            } else {
                break;
            }
        } else {
            break;
        }
    }

    let result = StarListsResult {
        viewer_login: viewer_login.clone(),
        lists: lists.clone(),
    };
    let expires_at = now + LISTS_CACHE_TTL_MS;
    lock_cache().lists.insert(
        cache_key.clone(),
        CacheEntry {
            expires_at,
            value: result.clone(),
        },
    );
    let persisted = PersistedListsCache {
        key: cache_key,
        fetched_at: now,
        expires_at,
        viewer_login,
        lists,
    };
    if let Ok(encoded) = serde_json::to_string(&persisted) {
        api.write_cache(ctx, WriteCacheOption::new(STAR_LISTS_CACHE_KEY, encoded));
    }
    Ok(result)
}

#[derive(Deserialize)]
struct GraphQLPrimaryLanguage {
    name: Option<String>,
}

#[derive(Deserialize)]
struct GraphQLRepoOwner {
    login: String,
    #[serde(rename = "avatarUrl")]
    avatar_url: Option<String>,
}

#[derive(Deserialize)]
struct GraphQLRepositoryNode {
    #[serde(rename = "databaseId")]
    database_id: Option<i64>,
    #[serde(default)]
    name: String,
    #[serde(rename = "nameWithOwner", default)]
    name_with_owner: String,
    description: Option<String>,
    #[serde(default)]
    url: String,
    #[serde(rename = "stargazerCount", default)]
    stargazer_count: i64,
    #[serde(rename = "primaryLanguage")]
    primary_language: Option<GraphQLPrimaryLanguage>,
    owner: Option<GraphQLRepoOwner>,
}

#[derive(Deserialize)]
struct GraphQLListItemsConnection {
    #[serde(rename = "pageInfo")]
    page_info: Option<GraphQLPageInfo>,
    #[serde(default)]
    nodes: Vec<Option<GraphQLRepositoryNode>>,
}

#[derive(Deserialize)]
struct GraphQLListNode {
    items: Option<GraphQLListItemsConnection>,
}

#[derive(Deserialize)]
struct StarListItemsQueryData {
    node: Option<GraphQLListNode>,
}

pub fn list_user_list_items(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    list_id: &str,
) -> Result<Vec<GitHubRepository>, String> {
    let now = now_ms();
    let cache_key = json!({
        "token": settings.personal_access_token,
        "listId": list_id,
    })
    .to_string();

    if let Some(entry) = lock_cache().list_items.get(&cache_key) {
        if entry.expires_at > now {
            return Ok(entry.value.clone());
        }
    }

    let query = r#"query StarListItems($listId: ID!, $cursor: String) {
      node(id: $listId) {
        ... on UserList {
          items(first: 100, after: $cursor) {
            pageInfo { hasNextPage endCursor }
            nodes {
              ... on Repository {
                databaseId
                name
                nameWithOwner
                description
                url
                stargazerCount
                primaryLanguage { name }
                owner { login avatarUrl }
              }
            }
          }
        }
      }
    }"#;

    let mut repos = Vec::new();
    let mut cursor: Option<String> = None;

    loop {
        let vars = match &cursor {
            Some(c) => json!({ "listId": list_id, "cursor": c }),
            None => json!({ "listId": list_id }),
        };
        let data: StarListItemsQueryData =
            graphql_fetch(ctx, api, &settings.personal_access_token, query, vars)?;
        if let Some(conn) = data.node.and_then(|n| n.items) {
            for node in conn.nodes.into_iter().flatten() {
                if node.name_with_owner.is_empty() || node.url.is_empty() {
                    continue;
                }
                repos.push(GitHubRepository {
                    id: node.database_id.unwrap_or(0),
                    name: node.name,
                    full_name: node.name_with_owner,
                    description: node.description,
                    language: node.primary_language.and_then(|l| l.name),
                    stargazers_count: node.stargazer_count,
                    html_url: node.url,
                    starred_at: None,
                    owner: node.owner.map(|o| GitHubUser {
                        login: o.login,
                        avatar_url: o.avatar_url.unwrap_or_default(),
                    }),
                    ..Default::default()
                });
            }
            match conn.page_info {
                Some(pi) if pi.has_next_page && pi.end_cursor.is_some() => {
                    cursor = pi.end_cursor;
                }
                _ => break,
            }
        } else {
            break;
        }
    }

    lock_cache().list_items.insert(
        cache_key,
        CacheEntry {
            expires_at: now + LISTS_ITEMS_CACHE_TTL_MS,
            value: repos.clone(),
        },
    );
    Ok(repos)
}

pub fn matches_issue_search(issue: &GitHubIssue, search_text: &str) -> bool {
    if search_text.is_empty() {
        return true;
    }
    let lower = search_text.to_ascii_lowercase();
    issue.title.to_ascii_lowercase().contains(&lower)
        || issue.number.to_string().contains(&lower)
        || get_issue_repository_full_name(issue).contains(&lower)
        || issue
            .user
            .as_ref()
            .map(|u| u.login.to_ascii_lowercase().contains(&lower))
            .unwrap_or(false)
        || get_issue_assignee_logins(issue)
            .iter()
            .any(|l| l.to_ascii_lowercase().contains(&lower))
}

pub fn matches_repository_search(repo: &GitHubRepository, search_text: &str) -> bool {
    let trimmed = search_text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let full_name = repo.full_name.to_lowercase();
    let name = repo.name.to_lowercase();
    let desc = repo
        .description
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let lang = repo
        .language
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let owner = repo
        .owner
        .as_ref()
        .map(|o| o.login.to_lowercase())
        .unwrap_or_default();

    trimmed.split_whitespace().all(|token| {
        let lower = token.to_lowercase();
        full_name.contains(&lower)
            || name.contains(&lower)
            || desc.contains(&lower)
            || lang.contains(&lower)
            || owner.contains(&lower)
    })
}

pub fn matches_notification_search(n: &GitHubNotification, search_text: &str) -> bool {
    if search_text.is_empty() {
        return true;
    }
    let lower = search_text.to_ascii_lowercase();
    n.subject.title.to_ascii_lowercase().contains(&lower)
        || n.repository.full_name.to_ascii_lowercase().contains(&lower)
        || get_notification_type_title(&n.subject.subject_type)
            .to_ascii_lowercase()
            .contains(&lower)
        || get_notification_reason_label(&n.reason)
            .to_ascii_lowercase()
            .contains(&lower)
}

pub fn assign_issue_to_viewer(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
) -> Result<(), String> {
    let viewer = get_viewer(ctx, api, &settings.personal_access_token)?;
    let full = get_issue_repository_full_name(issue);
    let url = format!("{API_BASE}/repos/{full}/issues/{}/assignees", issue.number);
    let body = json!({ "assignees": [viewer.login] }).to_string();
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "POST", url, Some(body)),
    )?;
    invalidate_issue_caches();
    Ok(())
}

pub fn unassign_issue_from_viewer(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
) -> Result<(), String> {
    let viewer = get_viewer(ctx, api, &settings.personal_access_token)?;
    let full = get_issue_repository_full_name(issue);
    let url = format!("{API_BASE}/repos/{full}/issues/{}/assignees", issue.number);
    let body = json!({ "assignees": [viewer.login] }).to_string();
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "DELETE", url, Some(body)),
    )?;
    invalidate_issue_caches();
    Ok(())
}

pub fn close_issue(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
    state_reason: &str,
) -> Result<(), String> {
    let full = get_issue_repository_full_name(issue);
    let url = format!("{API_BASE}/repos/{full}/issues/{}", issue.number);
    let body = json!({ "state": "closed", "state_reason": state_reason }).to_string();
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "PATCH", url, Some(body)),
    )?;
    invalidate_issue_caches();
    Ok(())
}

pub fn reopen_issue(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    issue: &GitHubIssue,
) -> Result<(), String> {
    let full = get_issue_repository_full_name(issue);
    let url = format!("{API_BASE}/repos/{full}/issues/{}", issue.number);
    let body = json!({ "state": "open" }).to_string();
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "PATCH", url, Some(body)),
    )?;
    invalidate_issue_caches();
    Ok(())
}

pub fn create_issue_comment(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    owner: &str,
    repo: &str,
    number: i64,
    body: &str,
) -> Result<GitHubIssueComment, String> {
    let url = format!("{API_BASE}/repos/{owner}/{repo}/issues/{number}/comments");
    let payload = json!({ "body": body }).to_string();
    let (comment, _) = fetch_json::<GitHubIssueComment>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "POST", url, Some(payload)),
    )?;
    invalidate_issue_caches();
    Ok(comment)
}

fn is_allowed_image_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("").to_ascii_lowercase();
    host == "github.com"
        || host.ends_with(".githubusercontent.com")
        || host.ends_with(".s3.amazonaws.com")
}

fn stable_image_cache_key(url: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in url.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("img-{hash:016x}")
}

pub fn fetch_cached_images(
    ctx: &Context,
    api: &WoxApi,
    urls: &[String],
) -> HashMap<String, String> {
    let mut result = HashMap::new();
    let mut seen = HashSet::new();
    let mut pending = Vec::new();

    {
        let guard = lock_cache();
        for raw in urls {
            let url = raw.trim();
            if url.is_empty() || !seen.insert(url.to_string()) || !is_allowed_image_url(url) {
                continue;
            }
            if let Some(path) = guard.media_files.get(url) {
                if !path.is_empty() {
                    result.insert(url.to_string(), path.clone());
                    continue;
                }
            }
            if pending.len() < 24 {
                pending.push(url.to_string());
            }
        }
    }

    if pending.is_empty() {
        return result;
    }

    let reqs: Vec<HttpFetchOption> = pending
        .iter()
        .map(|url| {
            HttpFetchOption::new(url.clone())
                .method("GET")
                .header("User-Agent", USER_AGENT)
                .header("Accept", "image/*,*/*;q=0.8")
                .timeout_ms(4_500)
                .max_response_bytes(5 * 1024 * 1024)
                .follow_redirects(true)
                .response_binary(true)
                .save_to_cache(true)
                .cache_key(stable_image_cache_key(url))
        })
        .collect();

    let mut batch_opt = HttpFetchBatchOption::new(reqs);
    batch_opt.max_concurrency = 6;
    let batch = api.http_fetch_batch(ctx, batch_opt);
    if !batch.success {
        return result;
    }

    let mut guard = lock_cache();
    for (idx, res) in batch.results.iter().enumerate() {
        if res.success && (200..300).contains(&res.status_code) && !res.cached_file_path.is_empty() {
            if let Some(url) = pending.get(idx) {
                guard
                    .media_files
                    .insert(url.clone(), res.cached_file_path.clone());
                result.insert(url.clone(), res.cached_file_path.clone());
            }
        }
    }

    result
}

pub fn mark_notification_as_read(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    thread_id: &str,
) -> Result<(), String> {
    let url = format!("{API_BASE}/notifications/threads/{thread_id}");
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "PATCH", url, None),
    )?;
    invalidate_notification_caches(ctx, api);
    Ok(())
}

pub fn mark_notification_as_done(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    thread_id: &str,
) -> Result<(), String> {
    let url = format!("{API_BASE}/notifications/threads/{thread_id}");
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "DELETE", url, None),
    )?;
    invalidate_notification_caches(ctx, api);
    Ok(())
}

pub fn unsubscribe_from_notification(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    thread_id: &str,
) -> Result<(), String> {
    let url = format!("{API_BASE}/notifications/threads/{thread_id}/subscription");
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "DELETE", url, None),
    )?;
    invalidate_notification_caches(ctx, api);
    Ok(())
}

pub fn mark_all_notifications_as_read(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
) -> Result<(), String> {
    let url = format!("{API_BASE}/notifications");
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "PUT", url, Some("{}".to_string())),
    )?;
    invalidate_notification_caches(ctx, api);
    Ok(())
}

#[derive(Deserialize)]
struct RepoInvitation {
    id: i64,
    repository: GitHubNotificationRepo,
}

pub fn accept_repository_invitation(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    notification: &GitHubNotification,
) -> Result<(), String> {
    let (invitations, _) = fetch_json::<Vec<RepoInvitation>>(
        ctx,
        api,
        build_fetch_option(
            &settings.personal_access_token,
            "GET",
            format!("{API_BASE}/user/repository_invitations"),
            None,
        ),
    )?;
    let target = &notification.repository.full_name;
    let inv = invitations
        .into_iter()
        .find(|item| item.repository.full_name.eq_ignore_ascii_case(target))
        .ok_or_else(|| format!("No pending invitation found for {target}"))?;
    let url = format!("{API_BASE}/user/repository_invitations/{}", inv.id);
    fetch_empty(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "PATCH", url, None),
    )?;
    invalidate_notification_caches(ctx, api);
    Ok(())
}

pub fn get_issue_by_ref_optional(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    owner: &str,
    repo: &str,
    number: i64,
) -> Result<Option<GitHubIssue>, String> {
    let url = format!("{API_BASE}/repos/{owner}/{repo}/issues/{number}");
    Ok(fetch_json_optional::<GitHubIssue>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", url, None),
    )?
    .map(|(issue, _)| issue))
}

pub fn get_notification_thread_optional(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    thread_id: &str,
) -> Result<Option<GitHubNotification>, String> {
    let url = format!("{API_BASE}/notifications/threads/{thread_id}");
    let Some((notification, _)) = fetch_json_optional::<GitHubNotification>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", url, None),
    )?
    else {
        return Ok(None);
    };

    if matches!(
        notification.subject.subject_type.as_str(),
        "Issue" | "PullRequest"
    ) {
        if let Some(subj_url) = notification.subject.url.as_deref() {
            if subj_url.starts_with("https://api.github.com/")
                && get_subject_state(Some(subj_url)).is_none()
            {
                if let Ok((val, _)) = fetch_json::<Value>(
                    ctx,
                    api,
                    build_fetch_option(&settings.personal_access_token, "GET", subj_url, None),
                ) {
                    if let Some(state) = get_notification_subject_state_from_api_data(
                        &notification.subject.subject_type,
                        &val,
                    ) {
                        let now = now_ms();
                        let ttl = subject_state_ttl(&notification.updated_at, &state, now);
                        lock_cache().subject_states.insert(
                            subj_url.to_string(),
                            CacheEntry {
                                expires_at: now + ttl,
                                value: state,
                            },
                        );
                        persist_subject_states(ctx, api);
                    }
                }
            }
        }
    }

    Ok(Some(notification))
}

pub fn get_repository_optional(
    ctx: &Context,
    api: &WoxApi,
    settings: &PluginSettings,
    full_name: &str,
) -> Result<Option<GitHubRepository>, String> {
    let cache_key = json!({ "token": settings.personal_access_token }).to_string();
    {
        let guard = lock_cache();
        if let Some(rec) = guard.starred.get(&cache_key) {
            if let Some(repo) = rec
                .repos
                .iter()
                .find(|r| r.full_name.eq_ignore_ascii_case(full_name))
            {
                return Ok(Some(repo.clone()));
            }
        }
        if let Some(rec) = guard.user_repos.get(&cache_key) {
            if let Some(repo) = rec
                .repos
                .iter()
                .find(|r| r.full_name.eq_ignore_ascii_case(full_name))
            {
                return Ok(Some(repo.clone()));
            }
        }
    }

    let url = format!("{API_BASE}/repos/{full_name}");
    Ok(fetch_json_optional::<GitHubRepository>(
        ctx,
        api,
        build_fetch_option(&settings.personal_access_token, "GET", url, None),
    )?
    .map(|(repo, _)| repo))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_link_headers() {
        assert_eq!(parse_link_header(""), (false, None));
        let header = r#"<https://api.github.com/user/starred?per_page=100&page=2>; rel="next", <https://api.github.com/user/starred?per_page=100&page=18>; rel="last""#;
        assert_eq!(parse_link_header(header), (true, Some(18)));

        let last_only = r#"<https://api.github.com/user/starred?per_page=100&page=1>; rel="prev", <https://api.github.com/user/starred?per_page=100&page=2>; rel="last""#;
        assert_eq!(parse_link_header(last_only), (false, Some(2)));

        let malformed = r#"<https://api.github.com/user/starred?page=abc>; rel="last""#;
        assert_eq!(parse_link_header(malformed), (false, None));
    }

    #[test]
    fn matches_repository_search_supports_multi_token() {
        let repo = GitHubRepository {
            name: "insetter".to_string(),
            full_name: "chrisbanes/insetter".to_string(),
            description: Some("WindowInsets helper".to_string()),
            language: Some("Kotlin".to_string()),
            ..Default::default()
        };
        assert!(matches_repository_search(&repo, "insetter"));
        assert!(matches_repository_search(&repo, "kotlin insetter"));
        assert!(!matches_repository_search(&repo, "kotlin rust"));
    }

    #[test]
    fn allows_expected_github_and_s3_image_hosts() {
        assert!(is_allowed_image_url(
            "https://github.com/user-attachments/assets/596fdc49-9886-4eb8-9bfa-449b986f960e"
        ));
        assert!(is_allowed_image_url(
            "https://avatars.githubusercontent.com/u/1?s=40"
        ));
        assert!(is_allowed_image_url(
            "https://github-production-user-asset-6210df.s3.amazonaws.com/365778/image.png"
        ));
        assert!(!is_allowed_image_url("https://example.com/image.png"));
        assert!(!is_allowed_image_url("file:///tmp/image.png"));
    }

    #[test]
    fn mentioned_query_excludes_created_and_assigned_when_enabled() {
        assert_eq!(
            build_mentioned_issues_query("qianlifeng", "created:>=2026-11-17", true, true),
            "is:issue mentions:qianlifeng archived:false is:open created:>=2026-11-17 -author:qianlifeng -assignee:qianlifeng"
        );
        assert_eq!(
            build_mentioned_issues_query("qianlifeng", "created:>=2026-11-17", false, true),
            "is:issue mentions:qianlifeng archived:false is:open created:>=2026-11-17 -assignee:qianlifeng"
        );
        assert_eq!(
            build_mentioned_issues_query("qianlifeng", "created:>=2026-11-17", false, false),
            "is:issue mentions:qianlifeng archived:false is:open created:>=2026-11-17"
        );
    }

    #[test]
    fn issue_defs_partition_waves_and_skip_closed_when_excluded() {
        let settings = PluginSettings {
            personal_access_token: String::new(),
            number_of_results: 20,
            issue_sort: IssueSort::UpdatedDesc,
            show_created: true,
            show_assigned: true,
            show_mentioned: true,
            show_recently_closed: true,
            repository_filter_mode: RepositoryFilterMode::Exclude,
            repository_list: Vec::new(),
        };
        let open_only = build_issue_defs("u", &settings, "created:>=2026-01-01", "updated:>=2026-01-01", false);
        assert_eq!(open_only.len(), 3);
        assert_eq!(open_only[0].group, "Created");
        assert_eq!(open_only[0].wave, 1);
        assert_eq!(open_only[1].group, "Assigned");
        assert_eq!(open_only[1].wave, 1);
        assert_eq!(open_only[2].group, "Mentioned");
        assert_eq!(open_only[2].wave, 2);

        let with_closed = build_issue_defs("u", &settings, "created:>=2026-01-01", "updated:>=2026-01-01", true);
        assert_eq!(with_closed.len(), 6);
        assert!(with_closed[3..].iter().all(|d| d.recently_closed && d.wave == 3));
    }
}
