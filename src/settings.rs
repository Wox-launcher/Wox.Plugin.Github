use crate::types::{IssueSort, PluginSettings, RepositoryFilterMode};
use std::collections::HashSet;
use wox_plugin::{Context, WoxApi};

pub const DEFAULT_NUMBER_OF_RESULTS: usize = 20;

fn parse_bool(input: &str, default_val: bool) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return default_val;
    }
    trimmed == "true"
}

fn parse_number(input: &str, default_val: usize) -> usize {
    input
        .trim()
        .parse::<isize>()
        .ok()
        .filter(|&v| v > 0)
        .map(|v| v as usize)
        .unwrap_or(default_val)
}

fn parse_repository_filter_mode(input: &str) -> RepositoryFilterMode {
    match input.trim() {
        "include" => RepositoryFilterMode::Include,
        "exclude" => RepositoryFilterMode::Exclude,
        _ => RepositoryFilterMode::All,
    }
}

pub fn parse_repository_list(input: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in input.split(&[',', '\n', '\r'][..]) {
        let item = part.trim().to_ascii_lowercase();
        if !item.is_empty() && seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub fn get_settings(ctx: &Context, api: &WoxApi) -> PluginSettings {
    let pat = api.get_setting(ctx, "personalAccessToken");
    let num = api.get_setting(ctx, "numberOfResults");
    let sort = api.get_setting(ctx, "issueSort");
    let show_created = api.get_setting(ctx, "showCreated");
    let show_assigned = api.get_setting(ctx, "showAssigned");
    let show_mentioned = api.get_setting(ctx, "showMentioned");
    let show_recently_closed = api.get_setting(ctx, "showRecentlyClosed");
    let filter_mode = api.get_setting(ctx, "repositoryFilterMode");
    let repo_list = api.get_setting(ctx, "repositoryList");

    PluginSettings {
        personal_access_token: pat.trim().to_string(),
        number_of_results: parse_number(&num, DEFAULT_NUMBER_OF_RESULTS),
        issue_sort: IssueSort::from_str(&sort),
        show_created: parse_bool(&show_created, true),
        show_assigned: parse_bool(&show_assigned, true),
        show_mentioned: parse_bool(&show_mentioned, true),
        show_recently_closed: parse_bool(&show_recently_closed, false),
        repository_filter_mode: parse_repository_filter_mode(&filter_mode),
        repository_list: parse_repository_list(&repo_list),
    }
}
