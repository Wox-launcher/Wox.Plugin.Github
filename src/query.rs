use crate::types::{
    GitHubUserList, IssueGroupFilter, IssueRef, ParsedPluginQuery, QueryMode,
};
use wox_plugin::{PlainQuery, QueryHint, QueryHintElement};

pub const ISSUE_HINT_ID: &str = "issue";
pub const LIST_HINT_ID: &str = "list";

fn normalize_search(input: &str) -> String {
    input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn command_alias(token: &str) -> Option<QueryMode> {
    match token.to_ascii_lowercase().as_str() {
        "issue" | "issues" => Some(QueryMode::Issues),
        "notification" | "notifications" => Some(QueryMode::Notifications),
        "star" | "stars" | "starred" => Some(QueryMode::Starred),
        "list" | "lists" => Some(QueryMode::Lists),
        "repo" | "repos" | "repository" | "repositories" => Some(QueryMode::Repos),
        _ => None,
    }
}

pub fn build_issue_detail_query(trigger_keyword: &str, repository: &str, issue_number: i64) -> PlainQuery {
    let trigger = if trigger_keyword.trim().is_empty() {
        "gh"
    } else {
        trigger_keyword.trim()
    };
    let issue_ref = format!("{repository}#{issue_number}");
    let command_prefix = format!("{trigger} issues ");
    PlainQuery::input(format!("{command_prefix}{issue_ref}")).with_query_hint(QueryHint::new(vec![
        QueryHintElement::text("command", command_prefix),
        QueryHintElement::block(ISSUE_HINT_ID, issue_ref),
    ]))
}

pub fn build_list_detail_query(trigger_keyword: &str, list_name: &str) -> PlainQuery {
    let trigger = if trigger_keyword.trim().is_empty() {
        "gh"
    } else {
        trigger_keyword.trim()
    };
    let command_prefix = format!("{trigger} lists ");
    PlainQuery::input(format!("{command_prefix}{list_name}")).with_query_hint(QueryHint::new(vec![
        QueryHintElement::text("command", command_prefix),
        QueryHintElement::block(LIST_HINT_ID, list_name),
    ]))
}

pub fn parse_issue_ref(input: &str) -> Option<IssueRef> {
    let trimmed = input.trim();
    let (repo_part, num_part) = trimmed.split_once('#')?;
    let (owner, repo) = repo_part.split_once('/')?;
    let valid_ident = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if !valid_ident(owner) || !valid_ident(repo) {
        return None;
    }
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = num_part.parse::<i64>().ok()?;
    Some(IssueRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        number,
    })
}

fn parse_issue_ref_from_hint(hint: Option<&QueryHint>) -> Option<IssueRef> {
    let el = hint?
        .elements
        .iter()
        .find(|e| e.id == ISSUE_HINT_ID && e.kind == "block")?;
    parse_issue_ref(&el.value)
}

fn parse_list_name_from_hint(hint: Option<&QueryHint>) -> Option<String> {
    let el = hint?
        .elements
        .iter()
        .find(|e| e.id == LIST_HINT_ID && e.kind == "block")?;
    let trimmed = el.value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn with_issue_ref(mut parsed: ParsedPluginQuery, hint: Option<&QueryHint>) -> ParsedPluginQuery {
    if parsed.mode != QueryMode::Issues {
        return parsed;
    }
    parsed.issue_ref = parse_issue_ref_from_hint(hint).or_else(|| parse_issue_ref(&parsed.search));
    parsed
}

fn with_issue_group(mut parsed: ParsedPluginQuery) -> ParsedPluginQuery {
    if parsed.mode != QueryMode::Issues || parsed.issue_ref.is_some() {
        return parsed;
    }
    let (first_token, rest) = match parsed.search.split_once(' ') {
        Some((head, tail)) => (head, normalize_search(tail)),
        None => (parsed.search.as_str(), String::new()),
    };
    let group = match first_token.to_ascii_lowercase().as_str() {
        "created" => Some(IssueGroupFilter::Created),
        "assigned" => Some(IssueGroupFilter::Assigned),
        _ => None,
    };
    if let Some(g) = group {
        parsed.issue_group = Some(g);
        parsed.search = rest;
    }
    parsed
}

fn with_list_name(mut parsed: ParsedPluginQuery, hint: Option<&QueryHint>) -> ParsedPluginQuery {
    if parsed.mode != QueryMode::Lists {
        return parsed;
    }
    parsed.list_name = parse_list_name_from_hint(hint);
    parsed
}

pub fn parse_plugin_query(
    command: &str,
    search: &str,
    hint: Option<&QueryHint>,
) -> ParsedPluginQuery {
    let normalized_command = command.trim().to_ascii_lowercase();
    let normalized_search = normalize_search(search);

    match normalized_command.as_str() {
        "issues" => {
            return with_issue_group(with_issue_ref(
                ParsedPluginQuery {
                    mode: QueryMode::Issues,
                    search: normalized_search,
                    ..Default::default()
                },
                hint,
            ));
        }
        "starred" => {
            return ParsedPluginQuery {
                mode: QueryMode::Starred,
                search: normalized_search,
                ..Default::default()
            };
        }
        "lists" => {
            return with_list_name(
                ParsedPluginQuery {
                    mode: QueryMode::Lists,
                    search: normalized_search,
                    ..Default::default()
                },
                hint,
            );
        }
        "repos" => {
            return ParsedPluginQuery {
                mode: QueryMode::Repos,
                search: normalized_search,
                ..Default::default()
            };
        }
        "notifications" => {
            let lower = normalized_search.to_ascii_lowercase();
            if lower.starts_with("unread ") {
                return ParsedPluginQuery {
                    mode: QueryMode::Notifications,
                    search: normalize_search(&normalized_search[7..]),
                    unread_only: true,
                    ..Default::default()
                };
            }
            if lower == "unread" {
                return ParsedPluginQuery {
                    mode: QueryMode::Notifications,
                    unread_only: true,
                    ..Default::default()
                };
            }
            return ParsedPluginQuery {
                mode: QueryMode::Notifications,
                search: normalized_search,
                ..Default::default()
            };
        }
        _ => {}
    }

    if !normalized_search.is_empty() {
        let has_space_after_token = search.trim_start().contains(' ');
        let (first_token, rest, has_space) = match normalized_search.split_once(' ') {
            Some((head, tail)) => (head, normalize_search(tail), true),
            None => (normalized_search.as_str(), String::new(), false),
        };
        if let Some(mode) = command_alias(first_token) {
            if has_space || has_space_after_token {
                let lower_rest = rest.to_ascii_lowercase();
                if lower_rest.starts_with("unread ") {
                    return ParsedPluginQuery {
                        mode,
                        search: normalize_search(&rest[7..]),
                        unread_only: true,
                        ..Default::default()
                    };
                }
                if lower_rest == "unread" {
                    return ParsedPluginQuery {
                        mode,
                        unread_only: true,
                        ..Default::default()
                    };
                }
                return with_issue_group(with_list_name(
                    with_issue_ref(
                        ParsedPluginQuery {
                            mode,
                            search: rest,
                            ..Default::default()
                        },
                        hint,
                    ),
                    hint,
                ));
            }
        }
    }

    ParsedPluginQuery {
        mode: QueryMode::Home,
        search: normalized_search,
        ..Default::default()
    }
}

pub fn find_user_list<'a>(lists: &'a [GitHubUserList], name: &str) -> Option<&'a GitHubUserList> {
    let lower = normalize_search(name).to_lowercase();
    if lower.is_empty() {
        return None;
    }
    lists
        .iter()
        .find(|list| normalize_search(&list.name).to_lowercase() == lower)
}

fn strip_list_name_prefix(search: &str, list_name: &str) -> Option<String> {
    let name_norm = normalize_search(list_name);
    let search_norm = normalize_search(search);
    let name_tokens: Vec<&str> = name_norm.split_whitespace().collect();
    let search_tokens: Vec<&str> = search_norm.split_whitespace().collect();
    if name_tokens.is_empty() || search_tokens.len() < name_tokens.len() {
        return None;
    }
    let matches_prefix = search_tokens
        .iter()
        .zip(name_tokens.iter())
        .all(|(s_tok, n_tok)| s_tok.to_lowercase() == n_tok.to_lowercase());
    if !matches_prefix {
        return None;
    }
    Some(search_tokens[name_tokens.len()..].join(" "))
}

pub fn matches_user_list_search(list: &GitHubUserList, search_text: &str) -> bool {
    if search_text.is_empty() {
        return true;
    }
    let lower = search_text.to_ascii_lowercase();
    list.name.to_ascii_lowercase().contains(&lower)
        || list
            .description
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains(&lower)
        || list.slug.to_ascii_lowercase().contains(&lower)
}

pub fn user_list_url(viewer_login: &str, list: &GitHubUserList) -> String {
    format!("https://github.com/stars/{viewer_login}/lists/{}", list.slug)
}

pub struct ResolvedUserList<'a> {
    pub list: Option<&'a GitHubUserList>,
    pub repo_search: String,
    pub list_search: String,
}

pub fn resolve_user_list_query<'a>(
    lists: &'a [GitHubUserList],
    search: &str,
    list_name: Option<&str>,
) -> ResolvedUserList<'a> {
    if let Some(name) = list_name {
        let list = find_user_list(lists, name);
        let repo_search =
            strip_list_name_prefix(search, name).unwrap_or_else(|| normalize_search(search));
        return ResolvedUserList {
            list,
            repo_search,
            list_search: if list.is_some() {
                String::new()
            } else {
                name.to_string()
            },
        };
    }

    if let Some(exact) = find_user_list(lists, search) {
        return ResolvedUserList {
            list: Some(exact),
            repo_search: String::new(),
            list_search: String::new(),
        };
    }

    let mut best_match: Option<(&'a GitHubUserList, usize, usize, String)> = None;
    for list in lists {
        if let Some(rest) = strip_list_name_prefix(search, &list.name) {
            let norm = normalize_search(&list.name);
            let token_count = norm.split_whitespace().count();
            let char_count = norm.chars().count();
            let is_better = match &best_match {
                None => true,
                Some((_, best_tokens, best_chars, _)) => {
                    (token_count, char_count) > (*best_tokens, *best_chars)
                }
            };
            if is_better {
                best_match = Some((list, token_count, char_count, rest));
            }
        }
    }

    if let Some((list, _, _, rest)) = best_match {
        return ResolvedUserList {
            list: Some(list),
            repo_search: rest,
            list_search: String::new(),
        };
    }

    ResolvedUserList {
        list: None,
        repo_search: String::new(),
        list_search: search.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_refs_and_groups() {
        let q = parse_plugin_query("issues", "created bug", None);
        assert_eq!(q.mode, QueryMode::Issues);
        assert_eq!(q.issue_group, Some(IssueGroupFilter::Created));
        assert_eq!(q.search, "bug");

        let q_ref = parse_plugin_query("", "issue owner/repo#42", None);
        assert_eq!(q_ref.mode, QueryMode::Issues);
        assert_eq!(
            q_ref.issue_ref,
            Some(IssueRef {
                owner: "owner".into(),
                repo: "repo".into(),
                number: 42
            })
        );

        let q_no_space = parse_plugin_query("", "issues", None);
        assert_eq!(q_no_space.mode, QueryMode::Home);

        let q_trailing_space = parse_plugin_query("", "notifications ", None);
        assert_eq!(q_trailing_space.mode, QueryMode::Notifications);
        assert_eq!(q_trailing_space.search, "");

        let q_repos = parse_plugin_query("repos", "wox", None);
        assert_eq!(q_repos.mode, QueryMode::Repos);
        assert_eq!(q_repos.search, "wox");

        let q_repo_alias = parse_plugin_query("", "repo my-lib", None);
        assert_eq!(q_repo_alias.mode, QueryMode::Repos);
        assert_eq!(q_repo_alias.search, "my-lib");
    }

    fn make_list(name: &str) -> GitHubUserList {
        GitHubUserList {
            id: name.to_string(),
            name: name.to_string(),
            description: None,
            slug: name.to_lowercase(),
            is_private: false,
            items_count: 1,
        }
    }

    #[test]
    fn resolves_star_list_with_spaces_and_emoji() {
        let lists = vec![
            make_list("Android"),
            make_list("Android 🤖"),
            make_list("App"),
        ];

        let exact = resolve_user_list_query(&lists, "Android 🤖", None);
        assert_eq!(exact.list.map(|l| l.name.as_str()), Some("Android 🤖"));
        assert_eq!(exact.repo_search, "");

        let unhinted = resolve_user_list_query(&lists, "Android 🤖 insetter", None);
        assert_eq!(unhinted.list.map(|l| l.name.as_str()), Some("Android 🤖"));
        assert_eq!(unhinted.repo_search, "insetter");

        let hinted_with_prefix =
            resolve_user_list_query(&lists, "Android 🤖 insetter", Some("Android 🤖"));
        assert_eq!(
            hinted_with_prefix.list.map(|l| l.name.as_str()),
            Some("Android 🤖")
        );
        assert_eq!(hinted_with_prefix.repo_search, "insetter");

        let hinted_stripped = resolve_user_list_query(&lists, "insetter", Some("Android 🤖"));
        assert_eq!(
            hinted_stripped.list.map(|l| l.name.as_str()),
            Some("Android 🤖")
        );
        assert_eq!(hinted_stripped.repo_search, "insetter");

        let boundary = resolve_user_list_query(&lists, "Apple", None);
        assert!(boundary.list.is_none());
        assert_eq!(boundary.list_search, "Apple");
    }
}
