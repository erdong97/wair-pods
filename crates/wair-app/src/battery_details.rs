//! Passive observations for the currently attached device only. Session ranges stay in memory. The graph uses battery_log.
use super::{Battery, BatteryStatus, El, Snapshot, State, TextStyle, Tx, backend::Live, col, el, icon, label, row, surface, t, text, tf, ui};

#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Levels {
    first: u8,
    low: u8,
    high: u8,
}

/// Use only observed discharge in the current connection. The case is excluded:
/// it has intermittent loads when the buds go back in.
#[derive(Default)]
struct Forecast {
    changes: std::collections::VecDeque<(u64, u8)>,
}

impl Forecast {
    fn observe(&mut self, sec: u64, battery: Battery) {
        let Some(n) = battery.percent.filter(|_| battery.status == BatteryStatus::Discharging) else {
            self.changes.clear();
            return;
        };
        if let Some(&(at, last)) = self.changes.back() {
            if sec < at || sec-at > 15*60 || n > last {
                self.changes.clear();
            } else if n == last { return; }
        }
        while self.changes.front().is_some_and(|&(t,_)| sec-t > 45*60) {
            self.changes.pop_front();
        }
        self.changes.push_back((sec,n));
    }

    fn minutes(&self, sec: u64) -> Option<u64> {
        let &(begin, first) = self.changes.front()?;
        let &(last, current) = self.changes.back()?;
        let elapsed = last.checked_sub(begin)?;
        let drop = u64::from(first.checked_sub(current)?);
        if self.changes.len() < 3 || drop < 2 || elapsed < 300 || sec.checked_sub(last)? > 15*60 || current == 0 { return None; }
        let remaining = (elapsed*u64::from(current)/drop).saturating_sub(sec-last);
        if remaining == 0 { return None; }
        let mins = (remaining+30)/60;
        Some(if mins < 10 { mins.max(1) } else { ((mins+2)/5)*5 })
    }
}

#[derive(Default)]
pub(super) struct Stats {
    forecasts: [Forecast; 4],
    start: Option<std::time::Instant>,
    pair: Option<(u64, bool)>,
    levels: [Option<Levels>; 4],
    part: usize,
    day: bool,
    hover: Option<usize>,
    demo: bool,
}

fn readings(live: &Live) -> [Battery; 4] { [live.left, live.right, live.case, live.headphone] }

impl Stats {
    pub(super) fn observe(&mut self, snap: &Snapshot) {
        let pair = snap.attached.map(|a| (a, snap.limited()));
        if self.pair != pair {
            self.pair = pair;
            self.levels = [None; 4];
            self.forecasts = Default::default();
            self.start = Some(std::time::Instant::now());
            self.hover = None;
            self.part = 0;
        }
        let Some(live) = snap.live.as_ref().filter(|l| pair.is_some() && !l.battery_cached) else {
            self.forecasts = Default::default();
            return;
        };
        let sec = self.start.map_or(0, |t| t.elapsed().as_secs());
        for (track, b) in self.forecasts.iter_mut().zip(readings(live)) { track.observe(sec, b); }
        for (slot, b) in self.levels.iter_mut().zip(readings(live)) {
            let Some(pct) = b.percent else { continue };
            let levels = slot.get_or_insert(Levels { first: pct, low: pct, high: pct });
            levels.low = levels.low.min(pct);
            levels.high = levels.high.max(pct);
        }
    }
}

impl Stats {
    pub(super) fn demo(&mut self) { self.demo = true; }
    pub(super) fn demo_forecast(&mut self) {
        self.start = Some(std::time::Instant::now()-std::time::Duration::from_secs(1800));
        for (index, first, drop) in [(0,96,11), (1,98,8)] {
            for i in 0..=drop {
                self.forecasts[index].observe(1800*u64::from(i)/u64::from(drop), Battery::new(Some(first-i), BatteryStatus::Discharging));
            }
        }
    }
}

fn points(samples: &crate::battery_log::Samples) -> impl Iterator<Item = (usize, u8, bool)> + '_ {
    samples.iter().enumerate().filter_map(|(i, value)| value.map(|(level, charging)| (i, level, charging)))
}

fn chart(stats: &Stats, single: bool, p: &ui::Pal) -> El {
    use rune::{Shape, canvas_with};
    let index = if single { 3 } else { stats.part };
    let width = if stats.day { 24 } else { 1 };
    let mut samples = if stats.demo { [None; 60] } else {
        crate::battery_log::samples(stats.pair.map_or(0, |v| v.0), index, width)
    };
    if stats.demo {
        for (i, sample) in samples.iter_mut().enumerate() {
            if (20..24).contains(&i) { continue; }
            *sample = Some(match index {
                2 => (42+(i*23/59) as u8, true),
                1 => (98-(i*8/59) as u8, false),
                _ => (96-(i*11/59) as u8, false),
            });
        }
    }
    let mut heading = row().w_full().center_y()
        .child(label(&t("battery.chart"), 14., 600., p.ink)).child(el().grow(1.));
    for day in [false, true] {
        let name = t(if day { "battery.day" } else { "battery.hour" });
        heading = heading.child(row().key(format!("period-{day}")).px(8.).h(26.).center().radius(13.)
            .fill(ui::blue().alpha(if stats.day == day { 0.14 } else { 0. }))
            .role("button").label(name.clone())
            .on_press(move |s: &mut State, tx: &mut Tx| { s.battery_stats.day = day; s.battery_stats.hover = None; tx.instant(); })
            .child(label(&name, 12., 600., if stats.day == day { ui::blue() } else { p.label2 })));
    }
    let mut card = col().w_full().gap(8.).child(heading);
    if !single {
        let mut parts = row().w_full().padding(3.).radius(10.).fill(p.track);
        for (i,key) in ["battery.leftBud","battery.rightBud","battery.case"].iter().enumerate() {
            let name = t(key);
            parts = parts.child(row().key(format!("component-{i}")).grow(1.).h(26.).radius(8.).center()
                .fill(if index == i { ui::knob() } else { p.track.alpha(0.) }).role("button").label(name.clone())
                .on_press(move |s: &mut State, tx: &mut Tx| { s.battery_stats.part = i; s.battery_stats.hover = None; tx.instant(); })
                .child(label(&name, 12., 600., if index == i { p.ink } else { p.label2 })));
        }
        card = card.child(parts);
    }
    if samples.iter().all(Option::is_none) { return card.child(note(t("battery.empty"), p)); }
    let ink = p.ink;
    let green = ui::green();
    let blue = ui::blue();
    let red = ui::red();
    let hover = stats.hover.and_then(|pos| points(&samples)
        .min_by_key(|(i, _, _)| i.abs_diff(pos)).map(|(i, _, _)| i));
    let plot = canvas_with(move |[w,h],_| {
        let mut shape = Shape::new();
        let step = w/60.;
        for i in 0..=4 {
            let y = 3. + (h-6.)*i as f32/4.;
            shape = shape.stroke([[0.,y],[w,y]],0.8,ink.alpha(0.12));
        }
        if let Some(i) = hover {
            let x = (i as f32+0.5)*step;
            shape = shape.stroke([[x,0.],[x,h]],1.,ink.alpha(0.35));
        }
        let mut previous = None;
        let mut series = points(&samples).peekable();
        while let Some((idx, level, charging)) = series.next() {
            let x = (idx as f32+0.5)*step;
            let y = h-3.-(h-6.)*f32::from(level)/100.;
            let color = if charging { blue } else if level <= 20 { red } else { green };
            if let Some(from) = previous {
                shape = shape.stroke([from,[x,y]],2.2,color);
            }
            let end = series.peek().is_none();
            if hover == Some(idx) || end || previous.is_none() {
                let size = if hover == Some(idx) { 6. } else { 4. };
                shape = shape.stroke([[x-0.01,y],[x+0.01,y]],size,color);
            }
            previous = Some([x,y]);
        }
        shape
    }).w_full().h(102.);
    let graph = col().key("battery-graph").grow(1.).min_w(0.).h(102.).hit()
        .on_pointer_move_local(|s: &mut State,e,tx| {
            if e.w > 0. {
                s.battery_stats.hover = Some(((e.x/e.w*60.) as usize).min(59));
                tx.instant();
            }
        })
        .on_hover_change(|s: &mut State,inside,tx| { if !inside { s.battery_stats.hover = None; tx.instant(); } })
        .child(plot);
    let axis = col().h(102.).child(label("100%",10.,500.,p.label2)).child(el().grow(1.))
        .child(label("50%",10.,500.,p.label2)).child(el().grow(1.)).child(label("0%",10.,500.,p.label2));
    card = card.child(row().w_full().gap(6.).child(graph).child(axis));
    let mut scale = row().w_full().pr(34.);
    for (i, name) in (if stats.day { ["−24h","−18h","−12h","−6h"] } else { ["−60m","−45m","−30m","−15m"] }).iter().enumerate() {
        scale = scale.child(label(name,10.,500.,p.label2)).child(el().key(format!("tick-{i}")).grow(1.));
    }
    card = card.child(scale.child(label(&t("battery.now"),10.,500.,p.label2)));
    if let Some(i) = hover {
        let age = (59-i) as u64*width;
        let time = if stats.day { format!("−{}…−{} min", age+width-1, age) } else { format!("−{age} min") };
        let value = samples[i].map_or_else(|| t("battery.empty"), |(n,c)| format!("{n}%  {}", if c { t("battery.charge") } else { String::new() }));
        card.child(note(format!("{time}    {value}"),p))
    } else {
        let mut legend = row().w_full().center_y().gap(5.);
        for (key,color) in [("battery.chart",green),("battery.charge",blue),("battery.lowLevel",red)] {
            legend = legend.child(el().size(7.,7.).radius(4.).fill(color)).child(label(&t(key),11.,500.,p.label2)).child(el().w(4.));
        }
        card.child(legend)
    }
}

fn duration_text(minutes: u64) -> String {
    let hours = minutes/60;
    let mins = minutes%60;
    let mut words = Vec::new();
    if hours > 0 { words.push(tf("battery.hours", &[("n", &hours.to_string())])); }
    if mins > 0 { words.push(tf("battery.minutes", &[("n", &mins.to_string())])); }
    tf("battery.remaining", &[("duration", &words.join(" "))])
}

fn status(b: Battery) -> &'static str {
    match (b.percent, b.status) {
        (_, BatteryStatus::Disconnected) => "battery.offline",
        (None, _) => "battery.noReading",
        (_, BatteryStatus::Charging) => "battery.charging",
        (_, BatteryStatus::Discharging) => "battery.discharging",
        (_, BatteryStatus::Unknown) => "battery.unknown",
    }
}

fn note(words: String, p: &ui::Pal) -> El {
    text(words).w_full().wrap().font(TextStyle::new(12., 480.)).color(p.label2)
}

pub(super) fn panel(s: &State, live: &Live, single: bool, p: &ui::Pal) -> El {
    const KEY: &str = "battery-details";
    let open = s.open_settings.contains(KEY);
    let single = single || live.headphone.percent.is_some();
    let mut header = row().key(KEY).w_full().h(38.).px(14.).center_y().gap(7.)
        .role("button").label(t("battery.details")).hover_fill(ui::shade(0.04))
        .on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            if !s.open_settings.remove(KEY) { s.open_settings.insert(KEY); }
        })
        .child(label(&t("battery.details"), 14., 600., p.ink))
        .child(el().grow(1.));
    if !single && let (Some(l), Some(r)) = (live.left.percent, live.right.percent) {
        header = header.child(label(&tf("battery.gap", &[("gap", &l.abs_diff(r).to_string())]), 12., 500., p.label2));
    }
    let panel = surface(col().key("battery-panel").w_full(), 14., p)
        .child(header.child(icon(if open { &ui::COLLAPSE } else { &ui::EXPAND }, 14.).color(p.label2)));
    if !open { return panel; }
    let names = ["battery.leftBud", "battery.rightBud", "battery.case", "battery.max"];
    let mut body = col().w_full().px(14.).pb(12.).gap(10.);
    body = body.child(chart(&s.battery_stats, single, p));
    for (i, b) in readings(live).into_iter().enumerate() {
        if single != (i == 3) { continue; }
        let color = b.percent.map_or(p.label2, |n| ui::level_color(n, b.status == BatteryStatus::Charging));
        let value = b.percent.map_or_else(|| "—".into(), |n| format!("{n}%"));
        let mut part = col().w_full().gap(4.)
            .child(row().w_full().center_y().gap(8.)
                .child(label(&t(names[i]), 14., 600., p.ink))
                .child(label(&t(status(b)), 12., 500., p.label2))
                .child(el().grow(1.))
                .child(label(&value, 16., 650., color)));
        if i != 2 && !live.battery_cached && b.status == BatteryStatus::Discharging && b.percent.is_some_and(|n| n > 0) {
            let stats = &s.battery_stats;
            let sec = stats.start.map_or(0, |t| t.elapsed().as_secs());
            let words = stats.forecasts[i].minutes(sec).map_or_else(|| t("battery.learning"), duration_text);
            part = part.child(text(words).w_full().wrap().font(TextStyle::new(13.,560.)).color(ui::blue()));
        }
        if let (Some(n), Some(v)) = (b.percent, s.battery_stats.levels[i]) && !live.battery_cached {
            if v.low == v.high {
                body = body.child(el().w_full().h(1.).fill(p.sep)).child(part.child(note(t("battery.unchanged"), p)));
                continue;
            }
            let delta = i16::from(n) - i16::from(v.first);
            let change = if delta == 0 { "0".to_owned() } else { format!("{delta:+}") };
            part = part.child(note(tf("battery.range", &[("first", &v.first.to_string()), ("change", &change),
                ("min", &v.low.to_string()), ("max", &v.high.to_string())]), p));
        }
        body = body.child(el().w_full().h(1.).fill(p.sep)).child(part);
    }
    let source = if live.battery_cached { "battery.cached" } else if s.snap.limited() { "battery.estimate" } else { "battery.source" };
    body = body.child(note(t(source), p));
    panel.child(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_cached_values_never_become_session_measurements() {
        let mut s = Stats::default();
        let mut snap = Snapshot { attached: Some(1), live: Some(Live::default()), ..Snapshot::default() };
        for pct in [Some(72), None, Some(0), Some(90)] {
            snap.live.as_mut().unwrap().left = Battery::new(pct, BatteryStatus::Discharging);
            s.observe(&snap);
        }
        assert_eq!(s.levels[0], Some(Levels { first: 72, low: 0, high: 90 }));
        assert_eq!(s.levels[1], None);
        snap.attached = Some(2);
        snap.live.as_mut().unwrap().battery_cached = true;
        s.observe(&snap);
        assert_eq!(s.levels, [None; 4]);
        snap.live.as_mut().unwrap().battery_cached = false;
        s.observe(&snap);
        assert_eq!(s.levels[0].unwrap().first, 90);
        s.observe(&Snapshot::default());
        assert_eq!(s.levels, [None; 4]);
    }

    #[test]
    fn forecast_needs_continuous_discharge_and_resets_on_charge_or_gap() {
        let mut track = Forecast::default();
        let level = |n| Battery::new(Some(n), BatteryStatus::Discharging);
        track.observe(0, level(80));
        track.observe(10, level(80));
        track.observe(120, level(79));
        assert_eq!(track.minutes(120), None);
        track.observe(360, level(78));
        assert_eq!(track.minutes(360), Some(235));
        assert_eq!(track.minutes(1500), None);
        track.observe(370, Battery::new(Some(78), BatteryStatus::Charging));
        assert!(track.changes.is_empty());
        track.observe(400, level(79));
        track.observe(1600, level(70));
        assert_eq!(track.changes.len(), 1);
        track.observe(1610, level(71));
        assert_eq!(track.changes.len(), 1);
        track.observe(1620, Battery::default());
        assert!(track.changes.is_empty());
    }

    #[test]
    fn graph_joins_distant_readings_without_inventing_samples() {
        let mut samples = [None; 60];
        samples[1] = Some((0, false));
        samples[47] = Some((92, true));
        samples[59] = Some((83, false));
        assert_eq!(points(&samples).collect::<Vec<_>>(), [(1, 0, false), (47, 92, true), (59, 83, false)]);
    }

    #[test]
    fn unknown_and_disconnected_are_not_empty_batteries() {
        assert_eq!(status(Battery::default()), "battery.noReading");
        assert_eq!(status(Battery::new(None, BatteryStatus::Disconnected)), "battery.offline");
        assert_eq!(status(Battery::new(Some(0), BatteryStatus::Charging)), "battery.charging");
    }
}
