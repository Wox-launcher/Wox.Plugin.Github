use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubUser {
    pub login: String,
    pub avatar_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubLabel {
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubIssue {
    pub id: i64,
    pub number: i64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub state_reason: Option<String>,
    pub html_url: String,
    pub repository_url: String,
    pub comments: i64,
    pub created_at: String,
    pub updated_at: String,
    pub user: Option<GitHubUser>,
    pub assignees: Vec<GitHubUser>,
    pub labels: Vec<GitHubLabel>,
    pub pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubIssueComment {
    pub id: i64,
    pub body: Option<String>,
    pub created_at: String,
    pub user: Option<GitHubUser>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubNotificationSubject {
    #[serde(rename = "type")]
    pub subject_type: String,
    pub title: String,
    pub url: Option<String>,
    pub latest_comment_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubNotificationRepo {
    pub full_name: String,
    pub html_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubNotification {
    pub id: String,
    pub unread: bool,
    pub reason: String,
    pub updated_at: String,
    pub subject: GitHubNotificationSubject,
    pub repository: GitHubNotificationRepo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubRepository {
    pub id: i64,
    pub name: String,
    pub full_name: String,
    pub description: Option<String>,
    pub language: Option<String>,
    pub stargazers_count: i64,
    pub html_url: String,
    pub starred_at: Option<String>,
    pub owner: Option<GitHubUser>,
    #[serde(rename = "private", default)]
    pub is_private: bool,
    #[serde(default)]
    pub fork: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub pushed_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubUserList {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub slug: String,
    #[serde(rename = "isPrivate")]
    pub is_private: bool,
    #[serde(rename = "itemsCount")]
    pub items_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubViewer {
    pub login: String,
    pub avatar_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepositoryFilterMode {
    #[default]
    All,
    Include,
    Exclude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IssueSort {
    #[default]
    UpdatedDesc,
    UpdatedAsc,
    CreatedDesc,
    CreatedAsc,
    CommentsDesc,
    CommentsAsc,
}

impl IssueSort {
    pub fn from_str(value: &str) -> Self {
        match value.trim() {
            "updated-asc" => Self::UpdatedAsc,
            "created-desc" => Self::CreatedDesc,
            "created-asc" => Self::CreatedAsc,
            "comments-desc" => Self::CommentsDesc,
            "comments-asc" => Self::CommentsAsc,
            _ => Self::UpdatedDesc,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UpdatedDesc => "updated-desc",
            Self::UpdatedAsc => "updated-asc",
            Self::CreatedDesc => "created-desc",
            Self::CreatedAsc => "created-asc",
            Self::CommentsDesc => "comments-desc",
            Self::CommentsAsc => "comments-asc",
        }
    }

    pub fn api_params(self) -> (&'static str, &'static str) {
        match self {
            Self::UpdatedAsc => ("updated", "asc"),
            Self::CreatedDesc => ("created", "desc"),
            Self::CreatedAsc => ("created", "asc"),
            Self::CommentsDesc => ("comments", "desc"),
            Self::CommentsAsc => ("comments", "asc"),
            Self::UpdatedDesc => ("updated", "desc"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StarredSort {
    #[default]
    StarredDesc,
    StarsDesc,
}

impl StarredSort {
    pub fn from_str(value: &str) -> Self {
        if value.trim() == "stars-desc" {
            Self::StarsDesc
        } else {
            Self::StarredDesc
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListItemSort {
    #[default]
    ListOrder,
    StarsDesc,
}

impl ListItemSort {
    pub fn from_str(value: &str) -> Self {
        if value.trim() == "stars-desc" {
            Self::StarsDesc
        } else {
            Self::ListOrder
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoSort {
    #[default]
    PushedDesc,
    UpdatedDesc,
    StarsDesc,
    NameAsc,
}

impl RepoSort {
    pub fn from_str(value: &str) -> Self {
        match value.trim() {
            "updated-desc" => Self::UpdatedDesc,
            "stars-desc" => Self::StarsDesc,
            "name-asc" => Self::NameAsc,
            _ => Self::PushedDesc,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PushedDesc => "pushed-desc",
            Self::UpdatedDesc => "updated-desc",
            Self::StarsDesc => "stars-desc",
            Self::NameAsc => "name-asc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoVisibility {
    #[default]
    All,
    Public,
    Private,
}

impl RepoVisibility {
    pub fn from_str(value: &str) -> Self {
        match value.trim() {
            "public" => Self::Public,
            "private" => Self::Private,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueryMode {
    #[default]
    Home,
    Issues,
    Notifications,
    Starred,
    Lists,
    Repos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueGroupFilter {
    Created,
    Assigned,
}

impl IssueGroupFilter {
    pub fn group_name(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Assigned => "Assigned",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRef {
    pub owner: String,
    pub repo: String,
    pub number: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedPluginQuery {
    pub mode: QueryMode,
    pub search: String,
    pub unread_only: bool,
    pub issue_ref: Option<IssueRef>,
    pub issue_group: Option<IssueGroupFilter>,
    pub list_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PluginSettings {
    pub personal_access_token: String,
    pub number_of_results: usize,
    pub issue_sort: IssueSort,
    pub show_created: bool,
    pub show_assigned: bool,
    pub show_mentioned: bool,
    pub show_recently_closed: bool,
    pub repository_filter_mode: RepositoryFilterMode,
    pub repository_list: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct IssueSection {
    pub group: String,
    pub group_score: i64,
    pub issues: Vec<GitHubIssue>,
}

#[derive(Debug, Clone)]
pub struct MyIssuesResult {
    pub sections: Vec<IssueSection>,
    pub viewer_login: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StarListsResult {
    #[serde(rename = "viewerLogin")]
    pub viewer_login: String,
    pub lists: Vec<GitHubUserList>,
}
