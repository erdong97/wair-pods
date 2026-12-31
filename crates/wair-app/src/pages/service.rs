//! What the service's state drives (`restartNeeded.tsx`, limited mode's note, the update note of
//! `home.tsx` and the Updates group of `windowsSettings.tsx`).

use rune::{Align, El, TextStyle, col, icon, row, text};

use super::texts;
use crate::backend::ServiceView;
use crate::i18n::{t, tf};
use crate::ui::{self, Pal, blue, label, surface};
use crate::{State, command};
use wair_win::service_status::UpdateStatus;

/// An empty state's card: a symbol in a tinted circle, a title, a body and the buttons under it.
fn notice(key: &str, glyph: &'static rune::Icon, tint: rune::Color, title: &str, body: &str, actions: Vec<El>, p: &Pal) -> El {
    surface(col().key(key.to_string()).w_full().px(24.0).pt(28.0).pb(24.0).gap(12.0).items_center(), 22.0, p)
        .child(row().size(64.0, 64.0).radius(32.0).center().fill(tint.alpha(0.14)).child(icon(glyph, 30.0).color(tint)))
        .child(text(title).font(TextStyle::new(19.0, 680.0)).color(ui::ink().alpha(0.92)).wrap().align(Align::Center).w(312.0))
        .child(text(body).role("alert").font(TextStyle::new(14.0, 480.0)).color(ui::ink().alpha(0.62)).wrap().align(Align::Center).w(312.0))
        .child(col().w_full().pt(8.0).gap(8.0).items_center().children(actions))
}

/// After a first install: usbip-win2 works only after Windows restarts. "Restart now" asks first,
/// as open work would be lost; "Later" leaves settings accessible until the service starts.
pub fn restart_needed(confirming: bool, p: &Pal) -> Vec<El> {
    let actions = if confirming {
        vec![
            ui::primary("restart-confirm", &t("restart.confirmRestart"), false).w(260.0)
                .on_press(|_: &mut State| command(|c| c.restart_windows())),
            ui::subtle("restart-cancel", &t("restart.cancel"), p).w(260.0)
                .on_press(|s: &mut State| s.restart_confirm = false),
        ]
    } else {
        vec![
            ui::primary("restart-now", &t("restart.now"), false).w(260.0)
                .on_press(|s: &mut State| s.restart_confirm = true),
            ui::subtle("restart-later", &t("restart.later"), p).w(260.0)
                .on_press(|s: &mut State| s.restart_deferred = true),
        ]
    };
    let body = t(if confirming { "restart.confirm" } else { "restart.body" });
    vec![notice("restart", &ui::POWER, blue(), &t("restart.title"), &body, actions, p)]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Takeover {
    #[default]
    Idle,
    Confirm,
    Sent,
}

fn can_request(s: &State) -> bool {
    s.snap.service.native() && !s.snap.pairs.iter().any(|d| d.link_up)
        && !s.snap.service.update_busy() && s.takeover != Takeover::Sent
}

#[cfg(test)]
#[test]
fn takeover_needs_native_and_all_pairs_disconnected() {
    use wair_win::service_status::State as Engine;
    let mut s = crate::demo_state();
    s.snap.service.state = Some(Engine::Native);
    assert!(!can_request(&s));
    s.snap.pairs[0].link_up = false;
    assert!(can_request(&s));
    s.takeover = Takeover::Confirm;
    assert!(can_request(&s));
    s.takeover = Takeover::Sent;
    assert!(!can_request(&s));
    s.takeover = Takeover::Idle;
    for state in [Engine::NotRunning, Engine::Starting, Engine::Unsupported, Engine::Running, Engine::Updating] {
        s.snap.service.state = Some(state);
        assert!(!can_request(&s));
    }
}

#[derive(Debug, PartialEq)]
enum Recovery { Start, Repair, Retry }

fn recovery(service: &ServiceView) -> Option<Recovery> {
    if service.restart_pending || service.state != Some(wair_win::service_status::State::NotRunning) {
        return None;
    }
    match service.detail.as_str() {
        "missing" | "disabled" => Some(Recovery::Repair),
        s if s.starts_with("stopped:") => Some(Recovery::Start),
        _ => Some(Recovery::Retry),
    }
}

#[test]
fn service_recovery_respects_restart_and_engine_state() {
    use wair_win::service_status::State as Engine;
    let mut svc = crate::demo_state().snap.service;
    svc.state = Some(Engine::NotRunning);
    svc.restart_pending = false;
    for (detail, action) in [("missing", Recovery::Repair), ("disabled", Recovery::Repair),
        ("stopped:1067", Recovery::Start), ("pipe:2", Recovery::Retry), ("denied", Recovery::Retry)] {
        svc.detail = detail.into();
        assert_eq!(recovery(&svc), Some(action));
    }
    svc.detail = "stopped:0".into();
    svc.restart_pending = true;
    assert_eq!(recovery(&svc), None);
    svc.restart_pending = false;
    svc.state = Some(Engine::Running);
    assert_eq!(recovery(&svc), None);
}

/// B2 is an engine state. Retrying the AAP channel cannot switch Windows drivers.
pub fn adapter_note(s: &State, p: &Pal) -> Option<El> {
    let service = &s.snap.service;
    if service.adapter_unsupported() { return Some(limited_note(p)); }
    if !service.control_blocked() { return None; }
    let waiting = s.takeover == Takeover::Sent;
    let confirming = s.takeover == Takeover::Confirm && can_request(s);
    let action = recovery(service);
    let (title, body) = if action.is_some() {
        ("adapter.unavailable", match service.detail.split(':').next().unwrap_or_default() {
            "stopped" => "adapter.stopped",
            "missing" => "adapter.notInstalled",
            "disabled" => "adapter.disabled",
            "pending" => "adapter.pending",
            "denied" => "adapter.denied",
            "pipe" => "adapter.channel",
            "timeout" => "adapter.timeout",
            _ => "adapter.noChannel",
        })
    } else if service.starting() {
        ("adapter.starting", "adapter.startingBody")
    } else if service.native() {
        ("adapter.nativeTitle", if waiting { "adapter.waiting" } else if confirming { "adapter.warning" } else { "adapter.nativeBody" })
    } else {
        ("adapter.unavailable", match service.detail.as_str() {
            "usbip-missing" => "adapter.missing",
            "none" => "adapter.none",
            _ if service.restart_pending => "toast.restartToFinish",
            _ => "adapter.down",
        })
    };
    let mut message = t(body);
    if action.is_some() {
        message.push_str("\nB1");
        if let Some(("pipe" | "stopped" | "scm", raw)) = service.detail.split_once(':')
            && let Ok(code) = raw.parse::<u32>() && code != 0 {
            message.push_str(&format!(" / Win32 {code}"));
        }
    }
    let mut card = surface(col().key("adapter-note").w_full().padding(16.0).gap(10.0), 18.0, p)
        .role("group").label(t(title))
        .child(row().gap(9.0).center_y()
            .child(icon(&ui::BLUETOOTH, 19.0).color(if service.starting() { blue() } else { ui::amber() }))
            .child(text(t(title)).font(TextStyle::new(15.0, 650.0)).color(ui::ink()).grow(1.0).min_w(0.0).wrap()))
        .child(text(message).role("note").font(TextStyle::new(13.0, 490.0)).color(p.label2).wrap());
    if let Some(action) = action {
        card = card.child(match action {
            Recovery::Start => ui::primary("start-service", &t("adapter.startService"), false)
                .on_press(|_: &mut State| command(|c| c.recover_service(true))),
            Recovery::Repair => ui::subtle("repair-service", &t("adapter.installer"), p)
                .on_press(|_: &mut State| super::launch("https://github.com/Liu223344/wair-pods/releases/latest")),
            Recovery::Retry => ui::subtle("retry-service", &t("adapter.retryService"), p)
                .on_press(|_: &mut State| command(|c| c.recover_service(false))),
        });
    }
    if service.native() && !waiting && !service.update_busy() {
        if !can_request(s) {
            card = card.child(ui::subtle("check-link", &t("adapter.checkLink"), p)
                .on_press(|_: &mut State| command(|c| c.refresh_links())));
        } else if confirming {
            card = card.child(ui::primary("confirm-takeover", &t("adapter.confirm"), false)
                .on_press(|s: &mut State| {
                    if s.takeover != Takeover::Confirm || !can_request(s) { return; }
                    s.takeover = Takeover::Sent;
                    command(|c| c.retry_bluetooth());
                }))
                .child(ui::subtle("cancel-takeover", &t("restart.cancel"), p)
                    .on_press(|s: &mut State| s.takeover = Takeover::Idle));
        } else {
            card = card.child(ui::primary("request-takeover", &t("adapter.retry"), false)
                .on_press(|s: &mut State| {
                    if can_request(s) { s.takeover = Takeover::Confirm; }
                }));
        }
    }
    Some(card)
}

/// Limited mode's note at the top of home: the adapter is not on USB (B3), so only what Windows
/// and the AirPods' adverts give works.
pub fn limited_note(p: &Pal) -> El {
    let body = tf("adapter.limitedBody", &[("code", "B3")]);
    surface(row().key("limited-note").w_full().padding(14.0).gap(12.0), 16.0, p)
        .role("group").label(t("adapter.limitedTitle"))
        .child(row().size(36.0, 36.0).radius(18.0).center().fill(ui::amber().alpha(0.14)).child(icon(&ui::WARNING, 18.0).color(ui::amber())))
        .child(col().grow(1.0).min_w(0.0).gap(3.0).pt(1.0)
            .child(text(t("adapter.limitedTitle")).font(TextStyle::new(14.0, 640.0)).color(ui::ink().alpha(0.9)).wrap())
            .child(text(body).role("note").font(TextStyle::new(13.0, 460.0)).color(ui::ink().alpha(0.62)).wrap()))
}

/// The same actions are available on the home card and in Windows settings.
fn update_action(service: &ServiceView) -> El {
    use UpdateStatus::*;
    let u = &service.update;
    let status = u.status;
    let available = !u.available.is_empty();
    if status == Downloading && let Some(percent) = u.progress {
        use std::f32::consts::{FRAC_PI_2, TAU};
        let mut ring = rune::Shape::new().stroke(ui::arc(16., 13.5, 0., TAU), 3., blue().alpha(0.20));
        if percent > 0 {
            ring = ring.stroke(ui::arc(16., 13.5, -FRAC_PI_2, -FRAC_PI_2+TAU*f32::from(percent)/100.), 3., blue());
        }
        return row().key("cancel-download").center_y().gap(7.).h(38.).px(4.).radius(18.)
            .hover_fill(blue().alpha(0.08)).role("button").label(t("update.cancel"))
            .on_press(|_: &mut State| command(|c| c.cancel_download()))
            .child(label(&format!("{percent}%"), 14., 650., blue()))
            .child(rune::el().size(32.,32.).shape(ring).center()
                .child(rune::el().size(10.,10.).radius(2.).fill(blue())));
    }
    if service.update_busy() { return ui::small_spinner(blue()); }
    // Never send the combined update command to a legacy service.
    let legacy = available && u.progress.is_none();
    let title = t(if legacy { "update.web" } else if status == Ready { "update.install" }
        else if available { "update.download" } else { "update.check" });
    row().key("update-action").h(32.).px(14.).radius(16.).center().fill(blue()).hover_brightness(1.06)
        .role("button").label(title.clone())
        .on_press(move |_: &mut State| {
            if legacy { super::launch("https://github.com/Liu223344/wair-pods/releases/latest"); }
            else if status == Ready { command(|c| c.install_update()); }
            else if available { command(|c| c.update_now()); }
            else { command(|c| c.check_update()); }
        })
        .child(label(&title, 13., 640., rune::Color::WHITE))
}

fn update_description(service: &ServiceView) -> String {
    let title = service.update_text();
    match service.update.status {
        UpdateStatus::Downloading if service.update.progress.is_some() => format!("{title}\n{}", t("update.stopHint")),
        UpdateStatus::Ready => format!("{title}\n{}", t("update.installHint")),
        _ => title,
    }
}

pub fn update_note(service: &ServiceView, p: &Pal) -> Option<El> {
    if !service.update_note() { return None; }
    let link = |key: &str, words: String, press: fn(&mut State)| {
        row().key(key.to_string()).py(2.0).radius(4.0).role("link").label(words.clone())
            .on_press(press).child(label(&words, 13.0, 600.0, blue()))
    };
    let mut links = row().gap(8.).center_y()
        .child(link("whats-new", t("update.whatsNew"), |_| command(|c| c.open_release_notes())));
    if service.update.status == UpdateStatus::Idle {
        links = links.child(label("·", 13., 600., ui::ink().alpha(0.35)))
            .child(link("hide-update", t("update.hide"), |s| {
                s.snap.service.dismissed = Some(s.snap.service.update.available.clone());
                command(|c| c.dismiss_update());
            }));
    }
    Some(surface(row().key("update-note").w_full().padding(14.).gap(10.).center_y(), 16., p)
        .role("group").label(t("update.title"))
        .child(col().grow(1.).min_w(0.).gap(4.)
            .child(text(update_description(service)).role("status").font(TextStyle::new(14., 560.)).color(p.ink).wrap())
            .child(links))
        .child(update_action(service)))
}

pub fn update_rows(service: &ServiceView) -> Vec<El> {
    let desc = update_description(service);
    let title = tf("update.version", &[("version", &service.version())]);
    let version = row().key("update-version").w_full().min_h(48.).px(16.).py(11.).gap(10.).center_y()
        .child(texts(&title, (!desc.is_empty()).then_some(desc.as_str())))
        .child(update_action(service));
    let policy = row().key("update-policy").w_full().px(16.).py(11.)
        .child(texts("Liu223344/wair-pods", Some(&t("update.splitPolicy"))));
    vec![version, policy]
}
