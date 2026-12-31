//! The Audio transfer page: lists paired Bluetooth audio sources (iPhone, Android phones, iPad,
//! etc.) and lets the user open `AudioPlaybackConnection` links while visualizing single-adapter
//! Bluetooth airtime load with a vertical stacked meter.

use rune::{Align, Color, El, TextStyle, col, el, row, text};
use wair_audio::pipeline::MicStatus;

use crate::backend::{
    AirPlayState, AudioSourceItem, AudioSourceStatus, BluetoothLoad, Conn, LOAD_CAPACITY, LoadBand, LoadKind, Snapshot,
};
use crate::i18n::{t, tf};
use crate::ui::{self, Pal, blue, label, surface};
use crate::{State, command};

use super::{group, launch, texts};

pub fn audio_sources(snap: &Snapshot, p: &Pal) -> Vec<El> {
    let view = &snap.audio_sources;
    let airpods_connected = snap.pairs.iter().any(|d| d.conn == Conn::Connected);
    let mic_active = matches!(snap.mic.status, MicStatus::Live | MicStatus::Starting)
        || snap.pairs.iter().any(|d| d.conn == Conn::Connected && d.low_latency_mic);
    let load = BluetoothLoad::estimate(airpods_connected, mic_active, &view.devices);

    let mut out = vec![
        text(t("sources.note"))
            .key("sources-note")
            .font(TextStyle::new(13.0, 500.0))
            .color(ui::ink().alpha(0.6))
            .wrap()
            .px(6.0),
        wifi_card(view.airplay, p),
        load_card(&load, p),
    ];

    let any_open = view.devices.iter().any(|d| d.status == AudioSourceStatus::Connected);
    let any_idle = view.devices.iter().any(|d| !matches!(d.status, AudioSourceStatus::Connected | AudioSourceStatus::Connecting));
    let loading = view.loading;

    let mut bar = row().key("sources-actions").w_full().gap(8.0).px(4.0);
    bar = bar.child(pill_button("sources-refresh", &t(if loading { "sources.refreshing" } else { "sources.refresh" }), !loading, |_: &mut State| {
        command(|c| c.refresh_audio_sources());
    }));
    if !view.devices.is_empty() {
        bar = bar
            .child(pill_button("sources-connect-all", &t("sources.connectAll"), any_idle, |_: &mut State| {
                command(|c| c.connect_all_audio_sources());
            }))
            .child(pill_button("sources-disconnect-all", &t("sources.disconnectAll"), any_open, |_: &mut State| {
                command(|c| c.disconnect_all_audio_sources());
            }));
    }
    out.push(bar);

    if view.error {
        out.push(
            surface(row().key("sources-error").w_full().padding(14.0).gap(10.0), 12.0, p)
                .child(text(t("sources.error")).font(TextStyle::new(13.0, 500.0)).color(p.label2).wrap().grow(1.0).min_w(0.0)),
        );
    }

    if view.devices.is_empty() {
        let msg = if loading { t("sources.refreshing") } else { t("sources.empty") };
        let mut empty = surface(col().key("sources-empty").w_full().padding(20.0).gap(12.0).items_center(), 12.0, p)
            .child(text(msg).font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.6)).wrap().align(Align::Center));
        if !loading {
            empty = empty.child(pill_button("sources-bt-settings", &t("sources.openBluetooth"), true, |_: &mut State| {
                launch("ms-settings:bluetooth");
            }));
        }
        out.push(empty);
        return out;
    }

    let rows: Vec<El> = view.devices.iter().map(|item| source_row(item, &load)).collect();
    out.extend(group("sources-list", Some("sources.devices"), rows, p));
    out
}

fn segment_color(kind: LoadKind, overloaded: bool) -> Color {
    match kind {
        LoadKind::Output => blue(),
        LoadKind::Mic => ui::amber(),
        LoadKind::Source => {
            if overloaded { ui::red() } else { ui::green() }
        }
        LoadKind::Peripherals => ui::ink().alpha(0.32),
    }
}

fn band_color(band: LoadBand) -> Color {
    match band {
        LoadBand::Ok => ui::green(),
        LoadBand::High => ui::amber(),
        LoadBand::Overloaded => ui::red(),
    }
}

fn wifi_card(airplay: AirPlayState, p: &Pal) -> El {
    let (status_key, accent) = match airplay {
        AirPlayState::Running => ("sources.airplayRunning", ui::green()),
        AirPlayState::Stopped => ("sources.airplayStopped", p.label2),
        AirPlayState::Downloading => ("sources.airplayDownloading", blue()),
        AirPlayState::DownloadFailed => ("sources.airplayFailed", ui::red()),
        AirPlayState::Missing => ("sources.airplayMissing", ui::amber()),
    };
    let mut header = col().grow(1.0).min_w(0.0).gap(4.0)
        .child(
            row().gap(8.0).center_y()
                .child(label(&t("sources.wifiTitle"), 15.0, 650.0, ui::ink().alpha(0.92)))
                .child(
                    row().h(20.0).px(8.0).center().radius(10.0).fill(ui::green().alpha(0.16))
                        .child(label(&t("sources.wifiBadge"), 11.0, 650.0, ui::green())),
                ),
        )
        .child(text(t(status_key)).font(TextStyle::new(12.5, 500.0)).color(accent).wrap());
    if airplay == AirPlayState::Running {
        header = header.child(
            text(t("sources.airplayHint")).font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(0.62)).wrap(),
        );
    }
    let btn = match airplay {
        AirPlayState::Running => pill_button("airplay-toggle", &t("sources.airplayStop"), true, |_: &mut State| {
            command(|c| c.stop_airplay());
        }),
        AirPlayState::Stopped => pill_button("airplay-toggle", &t("sources.airplayStart"), true, |_: &mut State| {
            command(|c| c.start_airplay());
        }),
        AirPlayState::Downloading => pill_button("airplay-toggle", &t("sources.airplayPreparing"), false, |_: &mut State| {}),
        AirPlayState::DownloadFailed => pill_button("airplay-toggle", &t("sources.airplayRetry"), true, |_: &mut State| {
            command(|c| c.download_airplay());
        }),
        AirPlayState::Missing => pill_button("airplay-toggle", &t("sources.airplayDownload"), true, |_: &mut State| {
            command(|c| c.download_airplay());
        }),
    };
    surface(
        col().key("sources-wifi-card").w_full().padding(14.0).gap(10.0)
            .child(row().w_full().gap(12.0).center_y().child(header).child(btn))
            .child(text(t("sources.androidWifiHint")).font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(0.55)).wrap()),
        14.0,
        p,
    )
}

fn load_card(load: &BluetoothLoad, p: &Pal) -> El {
    const BAR_W: f32 = 28.0;
    const BAR_H: f32 = 120.0;
    const MAX_SCALE: f32 = 100.0;

    let accent = band_color(load.band);
    let overloaded = load.band == LoadBand::Overloaded;
    let badge_text = match load.band {
        LoadBand::Ok => t("sources.loadOk"),
        LoadBand::High => t("sources.loadHigh"),
        LoadBand::Overloaded => t("sources.loadOver"),
    };
    let advice = match load.band {
        LoadBand::Ok => t("sources.adviceOk"),
        LoadBand::High => t("sources.adviceHigh"),
        LoadBand::Overloaded => t("sources.adviceOver"),
    };

    // Vertical stacked segments from top (empty headroom) down to bottom (active load).
    let clamped_total = (load.total as f32).min(MAX_SCALE);
    let empty_h = ((MAX_SCALE - clamped_total) / MAX_SCALE * BAR_H).max(0.0);
    let mut bar = col()
        .key("sources-load-bar")
        .size(BAR_W, BAR_H)
        .padding(3.0)
        .gap(2.0)
        .radius(9.0)
        .continuous_corners()
        .fill(ui::ink().alpha(0.08));
    if empty_h > 0.5 {
        bar = bar.child(el().w_full().h(empty_h));
    }
    // Render segments bottom-to-top so AirPods output sits at the base and sources stack on top.
    for (idx, seg) in load.segments.iter().enumerate().rev() {
        let seg_h = (seg.units as f32 / MAX_SCALE * (BAR_H - 12.0)).max(3.0);
        let fill = segment_color(seg.kind, overloaded);
        let piece = el().key(format!("load-seg-{idx}")).w_full().h(seg_h).radius(4.0).fill(fill);
        bar = bar.child(piece);
    }

    let meter = col()
        .key("sources-load-meter")
        .items_center()
        .gap(5.0)
        .child(label(&format!("{}%", load.total), 12.0, 700.0, accent))
        .child(bar)
        .child(label(&format!("{LOAD_CAPACITY}%"), 10.0, 500.0, p.label2));

    let mut legend = col().key("sources-load-legend").grow(1.0).min_w(0.0).gap(6.0);
    legend = legend.child(
        row().w_full().gap(8.0).center_y()
            .child(label(&t("sources.loadTitle"), 15.0, 650.0, ui::ink().alpha(0.92)))
            .child(
                row().h(20.0).px(8.0).center().radius(10.0).fill(accent.alpha(0.16))
                    .child(label(&badge_text, 11.0, 650.0, accent)),
            ),
    );
    for (idx, seg) in load.segments.iter().enumerate() {
        let name = match seg.kind {
            LoadKind::Output => t("sources.segOutput"),
            LoadKind::Mic => t("sources.segMic"),
            LoadKind::Source => tf("sources.segSource", &[("name", &seg.label)]),
            LoadKind::Peripherals => t("sources.segPeripherals"),
        };
        legend = legend.child(
            row().key(format!("load-row-{idx}")).w_full().gap(6.0).center_y()
                .child(el().size(7.0, 7.0).radius(3.5).fill(segment_color(seg.kind, overloaded)))
                .child(text(name).font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(0.78)).grow(1.0).min_w(0.0).wrap())
                .child(label(&format!("+{}%", seg.units), 12.0, 600.0, p.label2)),
        );
    }
    legend = legend.child(
        text(advice)
            .font(TextStyle::new(12.0, 500.0))
            .color(if overloaded { ui::red() } else { ui::ink().alpha(0.58) })
            .wrap()
            .pt(2.0),
    );

    surface(
        row().key("sources-load-card").w_full().padding(14.0).gap(14.0).center_y()
            .child(meter)
            .child(legend),
        14.0,
        p,
    )
}

fn source_row(item: &AudioSourceItem, load: &BluetoothLoad) -> El {
    let status_key = match item.status {
        AudioSourceStatus::Disconnected => "sources.statusDisconnected",
        AudioSourceStatus::Connecting => "sources.statusConnecting",
        AudioSourceStatus::Connected => "sources.statusConnected",
        AudioSourceStatus::TimedOut => "sources.statusTimedOut",
        AudioSourceStatus::Denied => "sources.statusDenied",
        AudioSourceStatus::Failed => "sources.statusFailed",
    };
    let on = item.status == AudioSourceStatus::Connected;
    let busy = item.status == AudioSourceStatus::Connecting;
    let action_key = if on { "sources.disconnect" } else if busy { "sources.statusConnecting" } else { "sources.connect" };
    let id = item.id.clone();

    let mut desc = t(status_key);
    if !on && !busy {
        let projected = load.after_adding_source();
        if projected > LOAD_CAPACITY {
            desc = format!("{desc} · {}", tf("sources.wouldOverload", &[("pct", &projected.to_string())]));
        }
    }

    row()
        .key(format!("source-{}", item.id))
        .w_full()
        .min_h(52.0)
        .px(16.0)
        .py(10.0)
        .gap(12.0)
        .center_y()
        .child(texts(&item.name, Some(&desc)))
        .child(pill_button(&format!("source-btn-{}", item.id), &t(action_key), !busy, move |_: &mut State| {
            let id = id.clone();
            if on {
                command(move |c| c.disconnect_audio_source(id));
            } else {
                command(move |c| c.connect_audio_source(id));
            }
        }))
}

fn pill_button(key: &str, text_label: &str, enabled: bool, on_press: impl Fn(&mut State) + 'static) -> El {
    row()
        .key(key.to_string())
        .h(30.0)
        .px(10.0)
        .center()
        .radius(15.0)
        .continuous_corners()
        .fill(blue().alpha(if enabled { 0.14 } else { 0.08 }))
        .opacity(if enabled { 1.0 } else { 0.5 })
        .disabled(!enabled)
        .role("button")
        .label(text_label)
        .on_press(on_press)
        .child(label(text_label, 12.5, 600.0, blue()).max_lines(1))
}
