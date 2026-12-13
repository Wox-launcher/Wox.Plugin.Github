use crate::{
    format::build_notification_url,
    github::{
        get_notification_thread_optional, is_repository_allowed, mark_notification_as_read,
        notification_page,
    },
    icons::icon_notification_inbox,
    settings::get_settings,
    types::{GitHubNotification, PluginSettings},
};
use wox_plugin::{
    Context, GetWidgetSnapshotsOption, GetWidgetSnapshotsResult, OpenUrlOption, PluginResult,
    RunWidgetActionOption, RunWidgetActionResult, WidgetAction, WidgetColor, WidgetEmptyState,
    WidgetItem, WidgetSnapshot, WoxApi,
};

const ID: &str = "unread-notifications";

fn unread_card(
    notifications: &[GitHubNotification],
    settings: &PluginSettings,
    open_label: &str,
    read_label: &str,
) -> WidgetSnapshot {
    let mut items = Vec::new();
    let mut actions = Vec::new();
    for n in notifications
        .iter()
        .filter(|n| n.unread && is_repository_allowed(&n.repository.full_name, settings))
        .take(12)
    {
        let open = format!("open/{}", n.id);
        let read = format!("read/{}", n.id);
        items.push(WidgetItem {
            id: n.id.clone(),
            title: n.subject.title.clone(),
            subtitle: Some(n.repository.full_name.clone()),
            action_id: Some(open.clone()),
            action_ids: Some(vec![open.clone(), read.clone()]),
            ..Default::default()
        });
        for (id, label, toolbar) in [
            (open, open_label, "i18n:action_open_in_browser"),
            (read, read_label, "i18n:action_mark_as_read"),
        ] {
            actions.push(WidgetAction {
                id,
                title: label.replace("{title}", &n.subject.title),
                toolbar_title: Some(toolbar.into()),
                ..Default::default()
            });
        }
    }
    WidgetSnapshot {
        items: Some(items),
        actions: Some(actions),
        card_action_ids: Some(vec![]),
        empty_state: Some(WidgetEmptyState {
            title: "i18n:widget_empty".into(),
            icon: Some(format!("svg:{}", icon_notification_inbox().image_data)),
            icon_tint: Some(WidgetColor::Value("$textSecondary".into())),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(super) fn snapshots(
    ctx: &Context,
    api: &WoxApi,
    option: GetWidgetSnapshotsOption,
) -> PluginResult<GetWidgetSnapshotsResult> {
    let settings = get_settings(ctx, api);
    let card = if settings.personal_access_token.is_empty() {
        WidgetSnapshot {
            empty_state: Some(WidgetEmptyState {
                title: "i18n:setup_token_required_title".into(),
                subtitle: Some("i18n:setup_token_required_subtitle".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    } else {
        unread_card(
            &notification_page(ctx, api, &settings, true)?,
            &settings,
            &api.get_translation(ctx, "widget_open_thread"),
            &api.get_translation(ctx, "widget_read_thread"),
        )
    };
    Ok(GetWidgetSnapshotsResult {
        snapshots: option
            .instances
            .into_iter()
            .filter(|r| r.widget_id == ID)
            .map(|r| WidgetSnapshot {
                instance_id: r.instance_id,
                ..card.clone()
            })
            .collect(),
    })
}

pub(super) fn widget_action(
    ctx: &Context,
    api: &WoxApi,
    option: RunWidgetActionOption,
) -> PluginResult<RunWidgetActionResult> {
    let Some((verb, id)) = option.action_id.split_once('/') else {
        return Ok(Default::default());
    };
    if option.widget_id != ID
        || !matches!(verb, "open" | "read")
        || id.is_empty()
        || !id.bytes().all(|c| c.is_ascii_digit())
    {
        return Ok(Default::default());
    }
    let settings = get_settings(ctx, api);
    if settings.personal_access_token.is_empty() {
        return Ok(Default::default());
    }
    let Some(n) = get_notification_thread_optional(ctx, api, &settings, id)? else {
        return Ok(Default::default());
    };
    if !is_repository_allowed(&n.repository.full_name, &settings) {
        return Ok(Default::default());
    }
    let success = if verb == "open" {
        api.open_url(ctx, OpenUrlOption::new(build_notification_url(&n)))
            .success
    } else {
        if n.unread {
            mark_notification_as_read(ctx, api, &settings, id)?;
        }
        true
    };
    Ok(RunWidgetActionResult { success })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{IssueSort, RepositoryFilterMode};

    #[test]
    fn empty_unread_card_includes_inbox_icon_and_secondary_tint() {
        let settings = PluginSettings {
            personal_access_token: String::new(),
            number_of_results: 20,
            issue_sort: IssueSort::default(),
            show_created: true,
            show_assigned: true,
            show_mentioned: true,
            show_recently_closed: false,
            repository_filter_mode: RepositoryFilterMode::default(),
            repository_list: Vec::new(),
        };
        let snap = unread_card(&[], &settings, "Open", "Read");
        let empty = snap.empty_state.expect("empty_state");
        assert_eq!(empty.title, "i18n:widget_empty");
        assert!(empty.icon.as_deref().unwrap_or("").starts_with("svg:<svg "));
        assert!(matches!(
            empty.icon_tint,
            Some(WidgetColor::Value(ref token)) if token == "$textSecondary"
        ));
    }
}
