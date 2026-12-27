//! Subscriptions view for managing followed channels and playlists.

use rune::{El, HasPopup, PopupItem, PopupMenu, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, TextInput};
use spool_protocol::SubscriptionRecord;

use crate::state::AppState;
use crate::theme::{METRICS, Paint};
use crate::ui::{format_relative_time, icons, pill, scroll_pane};

pub(crate) fn view(state: &AppState, p: Paint) -> El {
    let header = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pt(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            text(state.section.heading())
                .font(p.page_title())
                .color(p.text())
                .grow(1.0),
        )
        .child(
            Button::new(if state.subs_polling {
                "Polling..."
            } else {
                "Poll"
            })
            .variant(ButtonVariant::Neutral)
            .icon(&icons::REFRESH)
            .disabled(state.subs_polling)
            .on_press(|s: &mut AppState| s.poll_subscriptions(false))
            .build(p.k)
            .key("subscriptions-poll-button"),
        )
        .child(
            Button::new("Poll & Grab")
                .variant(ButtonVariant::Contrast)
                .disabled(state.subs_polling)
                .on_press(|s: &mut AppState| s.poll_subscriptions(true))
                .build(p.k)
                .key("subscriptions-poll-grab-button"),
        );

    let add_bar = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_sm)
        .px(METRICS.pad_outer)
        .pb(METRICS.gap_sm)
        .child(
            TextInput::new(&state.subscription_url_input)
                .label("Subscription URL")
                .placeholder("Channel or playlist URL to follow...")
                .on_edit(|s: &mut AppState| &mut s.subscription_url_input)
                .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_add_subscription())
                .build(p.k)
                .key("subscriptions-url-input")
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            Button::new("Add")
                .variant(ButtonVariant::Neutral)
                .on_press(AppState::submit_add_subscription)
                .build(p.k)
                .key("subscriptions-add-button"),
        );

    let mut rows = col().w_full().px(METRICS.pad_outer).gap(METRICS.gap_sm);

    if state.subscriptions.is_empty() {
        rows = rows.child(
            col()
                .w_full()
                .padding(METRICS.pad_outer)
                .radius(p.k.radius.md)
                .fill(p.bg_subtle())
                .border(METRICS.border_w, p.border())
                .gap(METRICS.gap_xs)
                .child(
                    text("No subscriptions yet")
                        .font(p.card_title())
                        .color(p.text()),
                )
                .child(
                    text(
                        "Add a YouTube channel or playlist URL above to check for new uploads and queue them.",
                    )
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .wrap(),
                ),
        );
    } else {
        for sub in &state.subscriptions {
            let selected = state.selected_subscription_id == Some(sub.id);
            let hovered = state.hovered_subscription_id == Some(sub.id);
            rows = rows.child(subscription_row(
                sub,
                state.snapshot_now_ms,
                selected,
                hovered,
                p,
            ));
        }
    }

    col()
        .key("subscriptions-pane")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(add_bar)
        .child(scroll_pane(
            "subscriptions-scroll-area",
            "subscriptions-scroll",
            rows,
            p,
        ))
}

fn subscription_row(
    sub: &SubscriptionRecord,
    now_ms: Option<i64>,
    selected: bool,
    hovered: bool,
    p: Paint,
) -> El {
    let sub_id = sub.id;
    let show_actions = hovered || selected;
    let bg = if selected {
        p.bg_elevated()
    } else {
        p.bg_subtle()
    };
    let border = if selected { p.accent() } else { p.border() };

    let display_title = sub
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&sub.url);
    let last_checked = match (sub.last_checked_ms, now_ms) {
        (Some(ms), Some(now)) => format!("Checked {}", format_relative_time(ms, now)),
        (Some(_), None) => "Checked".to_owned(),
        (None, _) => "Never".to_owned(),
    };

    let url_for_menu = sub.url.clone();

    let mut content = row()
        .w_full()
        .items_center()
        .gap(METRICS.gap_md)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(METRICS.gap_xs)
                .child(
                    text(display_title)
                        .font(p.card_title())
                        .color(p.text())
                        .max_lines(1)
                        .elide_middle()
                        .w_full(),
                )
                .child(
                    text(last_checked)
                        .font(p.k.ty.small)
                        .color(p.muted())
                        .max_lines(1)
                        .truncate_fade()
                        .w_full(),
                ),
        )
        .child(pill(sub.preset.as_str(), p.bg_base(), p.muted(), p));

    if show_actions {
        content = content.child(
            IconButton::new(&icons::TRASH)
                .variant(IconButtonVariant::GhostDanger)
                .control_size(ControlSize::Small)
                .help("Remove Subscription")
                .on_press(move |s: &mut AppState| s.delete_subscription(sub_id))
                .build(p.k)
                .key(format!("sub-remove-{sub_id}")),
        );
    }

    row()
        .key(format!("sub-row-{sub_id}"))
        .w_full()
        .min_h(METRICS.row_h)
        .padding(METRICS.pad_card)
        .items_center()
        .radius(p.k.radius.md)
        .fill(bg)
        .hover_fill(p.bg_elevated())
        .border(METRICS.border_w, border)
        .has_popup(HasPopup::Menu)
        .on_hover_change(move |s: &mut AppState, inside: bool, _tx: &mut Tx| {
            if inside {
                s.hovered_subscription_id = Some(sub_id);
            } else if s.hovered_subscription_id == Some(sub_id) {
                s.hovered_subscription_id = None;
            }
        })
        .on_press(move |s: &mut AppState, _tx: &mut Tx| {
            s.selected_subscription_id = Some(sub_id);
        })
        .on_secondary_press(move |s: &mut AppState, at, tx: &mut Tx| {
            s.selected_subscription_id = Some(sub_id);
            let url_pick = url_for_menu.clone();
            let menu = PopupMenu::new()
                .item(PopupItem::new("copy-url", "Copy URL"))
                .separator()
                .item(PopupItem::new("remove", "Remove"));
            tx.popup_menu(
                menu,
                at,
                move |st: &mut AppState, chosen, tx: &mut Tx| match chosen {
                    Some("copy-url") => {
                        tx.copy(&url_pick);
                        st.notice = Some("URL copied to clipboard.".to_owned());
                    }
                    Some("remove") => st.delete_subscription(sub_id),
                    _ => {}
                },
            );
        })
        .child(content)
}
