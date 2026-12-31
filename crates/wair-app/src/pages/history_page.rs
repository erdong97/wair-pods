//! Day-by-day heart history. Draw in local display time and never bridge missing readings.
use rune::{Color, El, Shape, canvas_with, col, el, icon, row};
use super::{Pal, State, label, surface, t, ui};
use crate::history::{self, Day, Reading};

const DAY: u32 = 24 * 60 * 60;
const SPANS: [u32; 14] = [DAY, 43200, 21600, 10800, 3600, 1800, 900, 600, 300, 120, 60, 30, 15, 10];
const FOLLOW_ZOOM: usize = 8; // Five minutes when starting from the full day.
const PAGE: usize = 6;
const GAP: u32 = 60;
const PAD: f32 = 6.;

#[derive(Default)]
pub struct Timeline {
    pub demo: bool,
    pending: Option<(bool, std::sync::mpsc::Receiver<std::io::Result<usize>>)>,
    csv_status: Option<String>,
    date: u32,
    cursor: Option<Reading>,
    zoom: usize,
    following: bool,
    focus: Option<u32>,
    dragging: bool,
    skip: usize,
}

fn date_text(d: u32) -> String { format!("{:04}-{:02}-{:02}", d/10000, d/100%100, d%100) }
fn clock(s: u32) -> String { format!("{:02}:{:02}:{:02}", s/3600, s/60%60, s%60) }
fn rose() -> Color { Color::srgb_u8(255, 55, 95) }
fn space() -> El { el().grow(1.) }

fn arrow(key: &str, previous: bool, enabled: bool, act: impl Fn(&mut State) + 'static) -> El {
    let name = t(if previous { "history.previous" } else { "history.next" });
    let b = row().key(key.to_owned()).size(32.,32.).center().radius(16.).fill(ui::fill())
        .role("button").label(name).child(label(if previous { "‹" } else { "›" },23.,500.,rose()));
    if enabled { b.hover_fill(rose().alpha(0.17)).on_press(act) } else { b.disabled(true).opacity(0.35) }
}

fn navigate(key: &str, previous: bool, date: Option<u32>) -> El {
    arrow(key, previous, date.is_some(), move |s| {
        s.timeline.date = date.unwrap_or_default();
        s.timeline.reset_chart();
        s.timeline.skip = 0;
    })
}

fn nearest(samples: &[Reading], second: u32) -> usize {
    let i = samples.partition_point(|r| r.second < second);
    if i == 0 { 0 }
    else if i == samples.len() || second - samples[i-1].second < samples[i].second - second { i-1 }
    else { i }
}

impl Timeline {
    pub fn busy(&self) -> bool { self.pending.is_some() }

    pub fn poll_transfer(&mut self, tx: &mut rune::Tx) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some((save, rx)) = &self.pending else { return false };
        let save = *save;
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => {
                tx.wake_after(std::time::Duration::from_millis(150));
                return false;
            }
            Ok(Ok(n)) => {
                if !save {
                    self.date = 0;
                    self.skip = 0;
                    self.reset_chart();
                }
                crate::i18n::tf(if save { "csv.exported" } else { "csv.imported" }, &[("count", &n.to_string())])
            }
            _ => t("csv.error"),
        };
        self.pending = None;
        self.csv_status = Some(result);
        true
    }

    pub fn reset_chart(&mut self) {
        self.cursor = None;
        self.zoom = 0;
        self.following = false;
        self.focus = None;
        self.dragging = false;
    }

    fn pan(&mut self, center: u32) {
        self.following = false;
        self.cursor = None;
        self.focus = Some(center);
    }

    fn toggle_follow(&mut self, newest: u32) {
        if self.following {
            let (a, b) = self.window(newest);
            self.pan(b - (b - a) / 2);
        } else {
            if self.zoom == 0 { self.zoom = FOLLOW_ZOOM; }
            self.date = 0;
            self.skip = 0;
            self.focus = None;
            self.cursor = None;
            self.following = true;
        }
    }

    fn window(&self, newest: u32) -> (u32, u32) {
        let width = SPANS[self.zoom];
        if self.following {
            let end = newest.clamp(width, DAY);
            return (end - width, end);
        }
        let center = self.focus.unwrap_or(newest);
        let end = (center + width / 2).clamp(width, DAY);
        (end - width, end)
    }
}

fn fraction(second: u32, a: u32, b: u32) -> f32 {
    if a == b { 0.5 } else { (second - a) as f32 / (b - a) as f32 }
}

fn inspect(x: f32, w: f32, data: &[Reading], a: u32, b: u32) -> Option<Reading> {
    if data.is_empty() { return None; }
    let width = (w - 2. * PAD).max(1.);
    let f = ((x - PAD) / width).clamp(0., 1.);
    let second = a + (f * (b - a) as f32).round() as u32;
    let r = data[nearest(data, second)];
    // Snap near an actual point, or between readings joined by a drawn segment.
    // A fixed time tolerance alone covers the entire plot at maximum zoom.
    let distance = (x - PAD - fraction(r.second, a, b) * width).abs();
    if distance <= 6. { return Some(r); }
    let at = a as f32 + f * (b - a) as f32;
    let next = data.partition_point(|sample| (sample.second as f32) < at);
    (next > 0 && next < data.len() && data[next].second - data[next - 1].second <= GAP).then_some(r)
}

/// Keep the extrema in each horizontal bucket, in time order. The list retains all samples.
fn series(data: &[Reading]) -> Vec<Vec<Reading>> {
    if data.is_empty() { return Vec::new(); }
    let start = data[0].second;
    let span = (data.last().unwrap().second-start).max(1);
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut i = 0;
    while i < data.len() {
        if i > 0 && data[i].second-data[i-1].second > GAP {
            lines.push(std::mem::take(&mut line));
        }
        let bucket = |j: usize| (data[j].second - start) * 320 / span;
        let (mut low, mut high, mut j) = (i, i, i+1);
        while j < data.len() && bucket(j) == bucket(i) && data[j].second-data[j-1].second <= GAP {
            if data[j].bpm < data[low].bpm { low = j; }
            if data[j].bpm > data[high].bpm { high = j; }
            j+=1;
        }
        for k in [i, low.min(high), low.max(high), j-1] {
            if line.last() != Some(&data[k]) { line.push(data[k]); }
        }
        i = j;
    }
    lines.push(line);
    lines
}

fn chart(day: &Day, tl: &Timeline, low: u8, high: u8, p: &Pal) -> El {
    let data = day.samples.clone();
    let newest = data.last().unwrap().second;
    let (a, b) = tl.window(newest);
    let visible = data.partition_point(|r| r.second < a)..data.partition_point(|r| r.second <= b);
    let point = tl.cursor.filter(|r| (a..=b).contains(&r.second));
    let floor = (low as i32-5)/10*10;
    let ceiling = ((high as i32+14)/10*10).max(floor+20);
    let lines = series(&data[visible.clone()]);
    let empty = lines.is_empty();
    let ink = ui::ink();
    let panel = p.cell;
    let plot = canvas_with(move |[w, h], _| {
        let mut shape = Shape::new();
        let xy = |r: Reading| {
            let t = fraction(r.second, a, b);
            let y = (ceiling-r.bpm as i32) as f32/(ceiling-floor) as f32;
            [PAD+t*(w-2.*PAD), PAD+y*(h-2.*PAD)]
        };
        let dot = |s: Shape, [x,y]: [f32;2], size, color| s.stroke([[x-0.01,y],[x+0.01,y]],size,color);
        for i in 0..=4 {
            let y = PAD + (h-2.*PAD)*i as f32/4.;
            shape = shape.stroke([[PAD,y],[w-PAD,y]],0.8,ink.alpha(0.10));
        }
        for line in &lines {
            let pts: Vec<_> = line.iter().copied().map(xy).collect();
            if pts.len()==1 { shape=dot(shape,pts[0],5.,rose()); }
            else { shape=shape.stroke(pts,2.2,rose()); }
        }
        if let Some(r) = point {
            let at = xy(r);
            shape = shape.stroke([[at[0],PAD],[at[0],h-PAD]],1.,rose().alpha(0.65));
            shape = dot(dot(shape,at,10.,rose()),at,5.,panel);
        }
        shape
    }).key("history-curve").w_full().h(170.);
    let mut plot = col().key("history-plot").h(170.).grow(1.).min_w(0.).hit()
        .on_pointer_move_local(move |s: &mut State, event, tx| {
            if !s.timeline.dragging {
                s.timeline.cursor = inspect(event.x, event.w, &data[visible.clone()], a, b);
                tx.instant();
            }
        })
        .on_hover_change(|s: &mut State, inside, tx| {
            if !inside { s.timeline.cursor = None; tx.instant(); }
        })
        .child(plot);
    if empty {
        plot = plot.child(row().absolute(0., 66.).w_full().center()
            .child(label(&t("history.gap"), 12., 500., p.label2).px(8.).py(5.).fill(panel)));
    }
    if b - a < DAY {
        plot = plot.on_drag(move |s: &mut State, d, tx| {
            let tl = &mut s.timeline;
            tx.instant();
            tl.cursor = None;
            if d.phase == rune::Phase::Down {
                tl.dragging = true;
                d.set_data_xy([d.x, b as f32]);
            }
            let [start, end] = d.data_xy();
            let shift = (start - d.x) * (b - a) as f32 / (d.w - 2. * PAD).max(1.);
            let right = (end + if d.cancelled() { 0. } else { shift }).round() as u32;
            tl.pan(right.clamp(b - a, DAY) - (b - a) / 2);
            if d.phase == rune::Phase::Up { tl.dragging = false; }
        });
    }
    if let Some(r) = point {
        let f = fraction(r.second, a, b);
        let top = if 2 * i32::from(r.bpm) > ceiling + floor { 109. } else { 5. };
        let room = |v: f32| el().flex_basis(0.).grow(v);
        let tip = col().px(10.).py(6.).gap(1.).items_center().radius(9.)
            .fill(rose()).box_shadow(rune::Shadow::core_animation(0., 2., 5., p.shadow))
            .child(label(&clock(r.second),11.,620.,Color::BLACK))
            .child(label(&format!("{} {}",r.bpm,t("hr.unit")),14.,720.,Color::BLACK));
        plot = plot.child(row().key("history-tip").absolute(0.,top).w_full()
            .child(room(f)).child(tip).child(room(1.-f)));
    }
    let axis = col().w(30.).h(170.)
        .child(label(&ceiling.to_string(),11.,500.,p.label2)).child(space())
        .child(label(&((ceiling+floor)/2).to_string(),11.,500.,p.label2)).child(space())
        .child(label(&floor.to_string(),11.,500.,p.label2));
    let mut times = row().w_full().pr(34.);
    if b - a == DAY {
        for hour in [0, 6, 12, 18, 24] {
            if hour != 0 { times = times.child(space()); }
            times = times.child(label(&format!("{hour:02}:00"),11.,480.,p.label2));
        }
    } else {
        times = times.child(label(&clock(a),11.,480.,p.label2)).child(space())
            .child(label(&clock(b),11.,480.,p.label2));
    }
    let mut graph = col().w_full().gap(3.).child(row().w_full().gap(4.).child(plot).child(axis)).child(times);
    let (glyph, action) = if tl.following {
        (&ui::FOLLOW_PAUSE, "history.pause")
    } else {
        (&ui::FOLLOW_PLAY, "history.play")
    };
    let follow = row().key("history-follow").size(32.,28.).center().radius(10.)
        .role("button").label(t(action)).hover_fill(ui::fill())
        .child(icon(glyph,20.).color(if tl.following { ui::blue() } else { ui::ink() }))
        .on_press(move |s: &mut State, tx: &mut rune::Tx| {
            tx.instant();
            s.timeline.toggle_follow(newest);
        });
    graph = graph.child(row().w_full().center().child(follow));
    let width = b - a;
    let control = |plus: bool, enabled: bool| {
        let (key, glyph, mark) = if plus { ("zoom-in", &ui::PLUS, "+") } else { ("zoom-out", &ui::MINUS, "−") };
        let button = row().key(key).size(28.,28.).center().radius(14.).role("button")
            .label(format!("{} {mark}", t("history.zoom")))
            .child(icon(glyph, 17.).color(ui::ink().alpha(0.8)));
        if !enabled { return button.disabled(true).opacity(0.32); }
        button.hover_fill(ui::fill()).on_press(move |s: &mut State, tx: &mut rune::Tx| {
            tx.instant();
            let tl = &mut s.timeline;
            tl.cursor = None;
            if tl.zoom == 0 { tl.focus = Some(newest); }
            tl.zoom = if plus { tl.zoom + 1 } else { tl.zoom - 1 };
            if tl.zoom == 0 { tl.reset_chart(); }
        })
    };
    let travel = DAY - width;
    let position = if travel == 0 { 1 } else { a as i32 };
    let bar = super::slider("history-time", &t("history.zoom"), position,
        super::Range { min: 0, max: travel.max(1) as i32, step: 1 }, move |s: &mut State, value, _| {
            if travel == 0 { return; }
            s.timeline.cursor = None;
            s.timeline.pan(value as u32 + width - width / 2);
        });
    let bar = if travel == 0 { bar.disabled(true).opacity(0.7) } else { bar };
    graph = graph.child(row().w_full().center_y().gap(8.).pt(4.)
        .child(control(false, tl.zoom > 0)).child(bar).child(control(true, width > 10)));
    graph
}

pub fn history_page(tl: &Timeline, p: &Pal) -> Vec<El> {
    let day = if tl.demo {
        Day { date: 20261228, samples: std::sync::Arc::new([68,70,69,74,72,78,83,81,87,85,78,72,74,73,75,70,72].into_iter()
            .enumerate().map(|(i,bpm)| Reading{second:33315+i as u32*15,bpm}).collect()), ..Day::default() }
    } else {
        let Some(day) = history::day(tl.date) else { return vec![label("…",16.,500.,p.label2)] };
        day
    };
    let data = &day.samples;
    let nav = row().w_full().center_y()
        .child(navigate("earlier", true, day.previous)).child(space())
        .child(label(&date_text(day.date),17.,640.,ui::ink())).child(space())
        .child(navigate("later", false, day.next));
    let mut out = vec![nav];
    let action = |save: bool| {
        let key = if save { "csv.export" } else { "csv.import" };
        let button = ui::subtle(key, &t(key), p).flex_basis(0.).grow(1.);
        if tl.busy() || (save && day.samples.is_empty() && day.previous.is_none() && day.next.is_none()) {
            return button.disabled(true).opacity(0.45);
        }
        button.on_press(move |s: &mut State, tx: &mut rune::Tx| {
            let tl = &mut s.timeline;
            if tl.demo || tl.busy() { return; }
            tl.csv_status = None;
            match history::transfer(save) {
                Ok(Some(rx)) => {
                    tl.pending = Some((save, rx));
                    tx.wake_after(std::time::Duration::from_millis(150));
                }
                Ok(None) => {}
                Err(_) => tl.csv_status = Some(t("csv.error")),
            }
        })
    };
    let mut files = col().w_full().gap(6.)
        .child(row().w_full().gap(8.).child(action(false)).child(action(true)))
        .child(label(&t("csv.privacy"),12.,480.,p.label2).wrap());
    if let Some(msg) = if tl.busy() { Some(t("csv.busy")) } else { tl.csv_status.clone() } {
        files = files.child(label(&msg,13.,520.,ui::ink()).wrap());
    }
    out.push(files);
    if day.failed { out.push(label(&t("history.failed"),13.,500.,rose()).wrap()); }
    if data.is_empty() {
        out.push(surface(col().w_full().py(38.).px(20.).items_center().gap(12.),18.,p)
            .child(icon(&ui::HEART,36.).color(rose()))
            .child(label(&t("history.empty"),18.,660.,ui::ink()))
            .child(label(&t("history.start"),14.,470.,p.label2).wrap()));
    } else {
        let n = data.len();
        let (latest_date, latest) = day.latest.unwrap_or((day.date, data[n-1]));
        let low=data.iter().map(|r|r.bpm).min().unwrap();
        let high=data.iter().map(|r|r.bpm).max().unwrap();
        let avg=(data.iter().map(|r|u64::from(r.bpm)).sum::<u64>() as f64/n as f64).round() as u8;
        let heading = row().w_full().center_y().gap(7.)
            .child(icon(&ui::HEART,18.).color(rose()))
            .child(label(&t("history.live"),14.,620.,rose()))
            .child(space()).child(label(&format!("{}  {}",date_text(latest_date),clock(latest.second)),12.,500.,p.label2));
        let value = row().w_full().center_y().gap(7.)
            .child(label(&latest.bpm.to_string(),36.,720.,ui::ink()))
            .child(label(&t("hr.unit"),13.,560.,p.label2));
        let mut stats=row().w_full();
        for (key,num) in [("history.min",low),("history.avg",avg),("history.max",high)] {
            stats=stats.child(col().grow(1.).flex_basis(0.).items_center().gap(3.)
                .child(label(&t(key),12.,480.,p.label2))
                .child(label(&num.to_string(),19.,660.,ui::ink())));
        }
        out.push(surface(col().w_full().padding(16.).gap(12.),18.,p)
            .child(heading).child(value).child(chart(&day,tl,low,high,p))
            .child(stats));
        let skip=tl.skip.min(n-1);
        let mut list=surface(col().w_full().px(16.).py(10.),16.,p);
        let header=row().w_full().center_y().gap(8.)
            .child(label(&t("history.all"),15.,650.,ui::ink())).child(label(&n.to_string(),13.,530.,p.label2))
            .child(space())
            .child(arrow("prev-set",true,skip>0,move|s|s.timeline.skip=skip.saturating_sub(PAGE)))
            .child(arrow("next-set",false,skip+PAGE<n,move|s|s.timeline.skip=skip+PAGE));
        list=list.child(header);
        for i in (0..n).rev().skip(skip).take(PAGE) {
            let r=data[i];
            let tint=if tl.cursor==Some(r) {rose()} else {ui::ink()};
            list=list.child(row().key(format!("reading-{i}")).w_full().h(39.).center_y().gap(7.)
                .on_hover_change(move |s: &mut State, inside, tx| {
                    if inside { s.timeline.cursor = Some(r); }
                    else if s.timeline.cursor == Some(r) { s.timeline.cursor = None; }
                    tx.instant();
                })
                .child(label(&clock(r.second),14.,500.,tint)).child(space())
                .child(label(&r.bpm.to_string(),15.,620.,tint)).child(label(&t("hr.unit"),12.,500.,p.label2)));
        }
        out.push(list);
    }
    out.push(label(&t("history.privacy"),12.,460.,p.label2).wrap().px(8.));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn follow_tracks_new_samples_until_paused_or_panned() {
        let mut tl = Timeline { date: 20261226, ..Default::default() };
        tl.toggle_follow(500);
        assert_eq!(tl.date, 0);
        assert_eq!(tl.window(500), (200, 500));
        assert_eq!(tl.window(501), (201, 501));
        tl.toggle_follow(501);
        assert_eq!(tl.window(600), (201, 501));
        tl.toggle_follow(600);
        assert_eq!(tl.window(600), (300, 600));
        tl.pan(200);
        assert!(!tl.following);
        assert_eq!(tl.window(601), (50, 350));
        tl.toggle_follow(3);
        assert_eq!(tl.window(3), (0, 300));
    }

    #[test]
    fn zoom_and_hover_are_independent_of_the_latest_reading() {
        let mut tl = Timeline::default();
        assert_eq!(tl.window(20100), (0, DAY));
        assert_eq!(tl.window(86399), (0, DAY));
        assert_eq!(clock(DAY), "24:00:00");
        tl.zoom = 1;
        assert_eq!(tl.window(85000), (43200, DAY));
        tl.zoom = 13;
        assert_eq!(tl.window(20100), (20095, 20105));
        tl.focus = Some(0);
        assert_eq!(tl.window(20100), (0, 10));
        tl.focus = Some(DAY);
        assert_eq!(tl.window(20100), (DAY - 10, DAY));
        let readings = [Reading{second:100,bpm:70},Reading{second:20100,bpm:90}];
        assert_eq!(inspect(PAD, 300., &readings, 100, 20100), Some(readings[0]));
        assert_eq!(inspect(150., 300., &readings, 100, 20100), None);
        assert_eq!(inspect(294., 300., &readings, 100, 20100), Some(readings[1]));
        assert!(series(&[]).is_empty());
        tl.reset_chart();
        assert_eq!(tl.window(20100), (0, DAY));
    }

    #[test]
    fn hovering_blank_space_at_maximum_zoom_does_not_invent_a_nearby_point() {
        let r = Reading { second: 100, bpm: 75 };
        assert_eq!(inspect(PAD, 300., &[r], 100, 110), Some(r));
        assert_eq!(inspect(293., 300., &[r], 100, 110), None);
        let later = Reading { second: 110, bpm: 85 };
        assert_eq!(inspect(190., 300., &[r, later], 100, 110), Some(later));
    }

    #[test]
    fn repeated_equal_samples_render_as_a_visible_dot() {
        let r = Reading { second: 100, bpm: 75 };
        assert_eq!(series(&[r, r, r]), vec![vec![r]]);
    }

    #[test]
    fn chart_preserves_first_point_gaps_and_extrema() {
        let mut d: Vec<_>=(0..5000).map(|second|Reading {second,bpm:80}).collect();
        assert_eq!(series(&d[..1]),vec![vec![d[0]]]);
        d[23].bpm=152;
        d[24].bpm=57;
        d.push(Reading {second:6500,bpm:72});
        let lines=series(&d);
        assert_eq!(lines.len(),2);
        assert!(lines[0].contains(&d[23]) && lines[0].contains(&d[24]));
        assert_eq!(nearest(&d,6490),5000);
        assert_eq!(clock(86399),"23:59:59");
    }
}
