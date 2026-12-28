//! Transport stays on one row. Secondary tools share a single collapsible side panel.
use super::*;
use crate::theme::with_alpha;
use crate::ui::fs_bold;
use player::{Deck, Panel, Repeat};
use rune::{Color, FileDialogOptions, ScrollSpec, row};

const INK: Color = Color {
    r: 0.91,
    g: 0.94,
    b: 1.,
    a: 1.,
};
const DIM: Color = Color {
    r: 0.40,
    g: 0.45,
    b: 0.54,
    a: 1.,
};
const ACCENT: Color = Color {
    r: 0.18,
    g: 0.77,
    b: 0.72,
    a: 1.,
};
const BAR: Color = Color {
    r: 0.007,
    g: 0.009,
    b: 0.014,
    a: 1.,
};
const LIFT: Color = Color {
    r: 0.026,
    g: 0.032,
    b: 0.045,
    a: 1.,
};
const TRACK: Color = Color {
    r: 0.10,
    g: 0.12,
    b: 0.15,
    a: 1.,
};

fn icon(key: &'static str, label: &str, glyph: El, selected: bool) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .size(34., 34.)
        .center()
        .radius(9.)
        .hover(LIFT)
        .fill(if selected {
            with_alpha(ACCENT, 0.15)
        } else {
            with_alpha(BAR, 0.)
        })
        .child(glyph)
}

fn chip(key: impl Into<String>, label: &str, active: bool) -> El {
    row()
        .key(key.into())
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .h(31.)
        .min_w(0.)
        .px(10.)
        .center()
        .radius(7.)
        .hover(TRACK)
        .fill(if active {
            with_alpha(ACCENT, 0.14)
        } else {
            LIFT
        })
        .child(
            text(label.to_owned())
                .font(fs_medium(12.))
                .color(if active { ACCENT } else { INK })
                .min_w(0.)
                .truncate(),
        )
}

fn change(f: impl Fn(&mut Deck) + 'static) -> impl Fn(&mut AppState) {
    move |s| {
        if let Some(d) = s.explorer.media.deck_mut() {
            d.motion();
            f(d)
        }
    }
}

fn label(value: impl Into<String>) -> El {
    text(value.into())
        .font(fs_medium(12.))
        .color(DIM)
        .min_w(0.)
        .truncate()
}

fn section(value: &str) -> El {
    text(value.to_owned()).font(fs_bold(13.)).color(INK).pt(8.)
}

fn glyph(d: &'static str) -> El {
    icons::svg_stroke(d, 17., INK)
}

fn slider(d: &Deck, width: f32, volume: bool) -> El {
    let p = d.player.as_ref();
    let (key, title, v, max) = if volume {
        (
            "media-volume",
            "Volume",
            p.map_or(1., |p| if p.muted() { 0. } else { p.volume() as f64 }),
            1.,
        )
    } else {
        (
            "media-seek",
            "Playback position",
            p.map_or(0., Player::time),
            p.and_then(Player::duration).unwrap_or(0.),
        )
    };
    let max = max.max(0.001);
    let v = v.clamp(0., max);
    let width = width.max(1.);
    let x = (v / max) as f32 * width;
    let line = |length: f32, color| {
        el().size(length, 4.)
            .absolute(0., 10.)
            .radius(2.)
            .fill(color)
    };
    let mut result = el()
        .key(key)
        .role("slider")
        .label(title)
        .size(width, 24.)
        .range_value(v, 0., max)
        .on_set_value(move |s: &mut AppState, value, _| {
            if let Some(player) = s.explorer.media.player() {
                if volume {
                    player::volume(player, value as f32)
                } else {
                    player.seek(value)
                }
            }
        })
        .on_drag(move |s: &mut AppState, drag: &mut Drag, tx| {
            let Some(p) = s.explorer.media.player() else {
                return;
            };
            let fraction = (drag.x / width).clamp(0., 1.);
            if volume {
                if drag.phase == Phase::Down {
                    drag.data = p.volume();
                }
                player::volume(
                    p,
                    if drag.cancelled() {
                        drag.data
                    } else {
                        fraction
                    },
                );
            } else if let Some(total) = p.duration().filter(|t| *t > 0.) {
                let at = total * f64::from(fraction);
                match drag.phase {
                    Phase::Down => {
                        drag.data = p.time() as f32;
                        p.seek_fast(at);
                    }
                    Phase::Move => p.seek_fast(at),
                    Phase::Up => p.seek(if drag.cancelled() {
                        drag.data as f64
                    } else {
                        at
                    }),
                }
            }
            tx.instant();
        })
        .child(line(width, TRACK))
        .child(line(x, ACCENT));
    if !volume {
        for at in [d.a, d.b].into_iter().flatten() {
            result = result.child(
                el().absolute(width * (at / max).clamp(0., 1.) as f32, 5.)
                    .size(2., 14.)
                    .fill(INK),
            );
        }
    }
    result.child(
        el().size(11., 11.)
            .absolute(x - 5.5, 6.5)
            .fill(INK)
            .radius(5.5),
    )
}

fn open_external(s: &mut AppState, source: ViewerSource) {
    match source {
        ViewerSource::Local(index) => {
            if index < s.explorer.order.len() {
                let path = s.explorer.full(index);
                s.explorer.media.close();
                shell_open(s, path, OpenAction::Open);
            }
        }
        ViewerSource::LocalExternal => {
            if let Some(path) = s
                .explorer
                .media
                .deck()
                .and_then(|d| d.source.local_path())
                .map(|p| p.to_string_lossy().into_owned())
            {
                s.explorer.media.close();
                shell_open(s, path, OpenAction::Open);
            }
        }
        ViewerSource::Url(_) => {
            if let Some(target_url) = s
                .explorer
                .media
                .deck()
                .and_then(|d| d.source.url())
                .map(str::to_owned)
                .filter(|u| url::is_http_url(u))
            {
                if let Err(err) = open::that_detached(&target_url) {
                    crate::ui::storage_state::toast_error(
                        s,
                        format!("Could not open URL in browser: {err}"),
                    );
                }
            }
        }
    }
}

fn header(s: &AppState, d: &Deck, source: ViewerSource, width: f32) -> El {
    let is_url = matches!(source, ViewerSource::Url(_));
    let title = match source {
        ViewerSource::Local(index) if index < s.explorer.order.len() => {
            s.explorer.entry(index).name.to_string()
        }
        _ => d.source.title(),
    };
    let back_label = if is_url {
        "Close player (Esc)"
    } else {
        "Back to folder (Esc)"
    };
    let mut head = row()
        .w_full()
        .h(54.)
        .px(14.)
        .center_y()
        .gap(7.)
        .fill(BAR)
        .child(
            icon("media-close", back_label, icons::back(17., INK), false)
                .on_press(|s: &mut AppState| s.explorer.media.close()),
        )
        .child(
            text(title)
                .font(fs_medium(14.))
                .color(INK)
                .grow(1.)
                .min_w(0.)
                .truncate(),
        );
    if width > 670. {
        if let Some((w, h)) = d.player.as_ref().and_then(Player::natural_size) {
            head = head.child(label(format!("{w} × {h}")));
        }
        match source {
            ViewerSource::Local(index) if index < s.explorer.order.len() => {
                head = head.child(
                    label(crate::format::format_bytes(s.explorer.entry(index).size)).pr(8.),
                );
            }
            ViewerSource::Url(_) => {
                if let Some(raw_url) = d.source.url() {
                    let host = url::url_host(raw_url);
                    if !host.is_empty() {
                        head = head.child(
                            row()
                                .px(8.)
                                .h(24.)
                                .center_y()
                                .radius(6.)
                                .fill(LIFT)
                                .child(label(host)),
                        );
                    }
                }
            }
            ViewerSource::LocalExternal | ViewerSource::Local(_) => {}
        }
    }
    head = head.child(
        icon(
            "media-open-url",
            if cfg!(target_os = "macos") {
                "Open media URL (⌘N)"
            } else {
                "Open media URL (Ctrl+N)"
            },
            glyph("M6.5 9.5 9.5 6.5M5 7.5 3.5 9a2.8 2.8 0 0 0 4 4L9 11.5M11 8.5 12.5 7a2.8 2.8 0 0 0-4-4L7 4.5"),
            s.explorer.media.url_dialog.is_some(),
        )
        .on_press_tx(open_url_dialog),
    );
    if is_url {
        head = head.child(
            icon(
                "media-copy-url",
                "Copy URL",
                glyph("M5.5 5.5h8v8h-8ZM3 10.5H2.5v-8h8V3"),
                false,
            )
            .on_press_tx(|s: &mut AppState, tx| {
                if let Some(u) = s
                    .explorer
                    .media
                    .deck()
                    .and_then(|d| d.source.url())
                    .map(str::to_owned)
                {
                    tx.copy(u);
                    crate::ui::storage_state::toast(s, "Copied media URL to clipboard.");
                }
            }),
        );
    }
    let queue = d.panel == Some(Panel::Queue);
    head.child(
        icon(
            "media-external",
            if is_url {
                "Open in browser"
            } else {
                "Open externally"
            },
            glyph("M9 2h5v5M14 2 7 9M6 3H2v11h11v-4"),
            false,
        )
        .on_press(move |s: &mut AppState| open_external(s, source)),
    )
    .child(
        icon(
            "media-queue",
            if is_url {
                "URL playlist (Q)"
            } else {
                "Folder queue (Q)"
            },
            icons::list(18., if queue { ACCENT } else { INK }),
            queue,
        )
        .on_press(|s: &mut AppState| player::panel(s, Panel::Queue)),
    )
    .child(
        icon(
            "media-full",
            "Toggle fullscreen (F)",
            glyph(if s.explorer.media.immersive {
                "M6 2v4H2M10 2v4h4M6 14v-4H2M10 14v-4h4"
            } else {
                "M2 6V2h4M10 2h4v4M2 10v4h4M10 14h4v-4"
            }),
            false,
        )
        .on_press_tx(player::fullscreen),
    )
}

fn transport(d: &Deck, width: f32) -> El {
    let p = d.player.as_ref();
    let playing = p.is_some_and(Player::is_playing);
    let muted = p.is_some_and(|p| p.muted() || p.volume() == 0.);
    let vol_pct = p.map_or(100., |p| if muted { 0. } else { p.volume() * 100. });
    let rate = p.map_or(1., Player::rate);
    let mut audio = row().center_y().gap(6.).grow(1.).min_w(0.).child(
        icon(
            "media-mute",
            if muted { "Unmute (M)" } else { "Mute (M)" },
            glyph(if muted {
                "M2 6h3l4-3v10l-4-3H2ZM11 6l4 4M15 6l-4 4"
            } else {
                "M1 6h3l4-3v10l-4-3H1ZM10.5 5.5q2 2.5 0 5M12.5 3q4 5 0 10"
            }),
            false,
        )
        .on_press(change(|d| {
            let Some(p) = &d.player else { return };
            if p.volume() == 0. {
                player::volume(p, 0.5)
            } else {
                p.set_muted(!p.muted())
            }
        })),
    );
    if width > 600. {
        audio = audio.child(slider(d, if width > 720. { 94. } else { 62. }, true));
    }
    if width > 720. {
        audio = audio.child(label(format!("{vol_pct:.0}%")).pl(5.));
    }
    let mut center = row().center_y().gap(if width > 650. { 12. } else { 5. });
    let jump = |forward| {
        icon(
            if forward { "media-next" } else { "media-prev" },
            if forward { "Next (N)" } else { "Previous (P)" },
            glyph(if forward {
                "M3 3 11 8 3 13ZM13 3v10"
            } else {
                "M13 3 5 8 13 13ZM3 3v10"
            }),
            false,
        )
        .on_press(move |s: &mut AppState| step(s, forward))
    };
    let skip_btn = |forward| {
        icon(
            if forward {
                "media-forward"
            } else {
                "media-rewind"
            },
            if forward {
                "Forward 10 seconds (L)"
            } else {
                "Back 10 seconds (J)"
            },
            text(if forward { "+10" } else { "−10" })
                .font(fs_medium(13.))
                .color(INK),
            false,
        )
        .on_press(change(move |d| {
            if let Some(p) = &d.player {
                skip(p, if forward { 10. } else { -10. });
            }
        }))
    };
    center = center.child(jump(false));
    if width > 480. {
        center = center.child(skip_btn(false));
    }
    let symbol = if playing {
        icons::pause(20., BAR)
    } else {
        rune::canvas(
            rune::Shape::new()
                .view_box(16., 16.)
                .fill_svg("M4 2 14 8 4 14Z", BAR),
        )
        .size(20., 20.)
    };
    center = center.child(
        icon(
            "media-play",
            if playing {
                "Pause (Space)"
            } else {
                "Play (Space)"
            },
            symbol,
            false,
        )
        .size(46., 46.)
        .radius(23.)
        .fill(ACCENT)
        .hover(INK)
        .on_press(change(|d| {
            if let Some(p) = &d.player {
                toggle(p);
            }
        })),
    );
    if width > 480. {
        center = center.child(skip_btn(true));
    }
    center = center.child(jump(true));
    let mut tools = row().grow(1.).min_w(0.).justify_end().center_y().gap(4.);
    if width > 600. {
        tools = tools.child(
            chip("media-speed", &format!("{rate}×"), rate != 1.)
                .help("Playback speed ([ and ])")
                .on_press(|s: &mut AppState| player::panel(s, Panel::Playback)),
        );
    }
    tools = tools
        .child(
            icon(
                "media-tracks",
                "Subtitles and tracks (V)",
                glyph("M1 3h14v10H1ZM4 7h3M9 7h3M4 10h1M7 10h5"),
                d.panel == Some(Panel::Tracks) || d.subtitle.is_some(),
            )
            .on_press(|s: &mut AppState| player::panel(s, Panel::Tracks)),
        )
        .child(
            icon(
                "media-options",
                "Playback settings",
                icons::settings(17., INK),
                d.panel == Some(Panel::Playback),
            )
            .on_press(|s: &mut AppState| player::panel(s, Panel::Playback)),
        );
    let end_label = match p {
        Some(p) => match p.duration() {
            Some(dur) if dur > 0. => time_label(dur),
            _ if matches!(p.state(), PlayerState::Playing | PlayerState::Ready)
                && !d.source.is_local() =>
            {
                "Live".into()
            }
            _ => "—".into(),
        },
        None => "—".into(),
    };
    let times = row()
        .w_full()
        .gap(14.)
        .center_y()
        .child(label(time_label(p.map_or(0., Player::time))).w(56.))
        .child(slider(d, width - 180., false))
        .child(label(end_label).w(56.));
    col()
        .w_full()
        .fill(BAR)
        .px(20.)
        .pt(6.)
        .pb(15.)
        .gap(5.)
        .child(times)
        .child(
            row()
                .w_full()
                .center_y()
                .child(audio)
                .child(center)
                .child(tools),
        )
}

fn playback(d: &Deck) -> El {
    let p = d.player.as_ref();
    let rate_now = p.map_or(1., Player::rate);
    let mut rates = row().w_full().gap(5.).flex_wrap();
    for rate in [0.5, 0.75, 1., 1.25, 1.5, 2.] {
        rates = rates.child(
            chip(format!("rate-{rate}"), &format!("{rate}×"), rate_now == rate).on_press(change(
                move |d| {
                    if let Some(p) = &d.player {
                        p.set_rate(rate);
                    }
                },
            )),
        );
    }
    let mut body = col()
        .w_full()
        .gap(9.)
        .child(section("Speed"))
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    chip("rate-less", "−", false)
                        .help("Slow down ([)")
                        .on_press(change(|d| d.speed(-0.25))),
                )
                .child(label(format!("{rate_now}×")))
                .child(
                    chip("rate-more", "+", false)
                        .help("Speed up (])")
                        .on_press(change(|d| d.speed(0.25))),
                ),
        )
        .child(rates)
        .child(section("Play order"))
        .child(
            chip(
                "media-repeat",
                match d.repeat {
                    Repeat::Off => "Stop after queue",
                    Repeat::One => "Repeat current item",
                    Repeat::All => "Repeat queue",
                },
                d.repeat != Repeat::Off,
            )
            .help("Cycle repeat mode (R)")
            .on_press(change(Deck::cycle_repeat)),
        )
        .child(section("Loop a section"))
        .child(
            chip(
                "media-mark",
                if d.b.is_some() {
                    "Clear loop"
                } else if d.a.is_some() {
                    "Set end point"
                } else {
                    "Set start point"
                },
                d.a.is_some(),
            )
            .help("Mark A, mark B or clear (B)")
            .on_press(change(Deck::mark)),
        );
    if let Some(a) = d.a {
        body = body.child(label(format!(
            "{}  –  {}",
            time_label(a),
            d.b.map_or_else(|| "…".into(), time_label)
        )));
        if d.b.is_none() {
            body = body.child(
                chip("media-clear-marks", "Cancel", false).on_press(change(Deck::clear_marks)),
            );
        }
    }
    if p.is_some_and(|p| !p.is_audio()) {
        body = body
            .child(section("Picture"))
            .child(
                chip(
                    "media-fit",
                    if d.fill {
                        "Fill and crop"
                    } else {
                        "Fit entire video"
                    },
                    d.fill,
                )
                .on_press(change(|d| d.fill = !d.fill)),
            )
            .child(
                row()
                    .gap(6.)
                    .child(
                        chip("media-step-back", "−1 frame", false)
                            .help("Previous frame (,)")
                            .on_press(change(|d| {
                                if let Some(p) = &d.player {
                                    p.step(-1);
                                }
                            })),
                    )
                    .child(
                        chip("media-step", "Next frame", false)
                            .help("Next frame (.)")
                            .on_press(change(|d| {
                                if let Some(p) = &d.player {
                                    p.step(1);
                                }
                            })),
                    ),
            );
        if let Some(frame) = p.and_then(Player::frame_duration).filter(|t| *t > 0.) {
            body = body.child(label(format!("{:.2} fps", 1. / frame)));
        }
    }
    let url_hint = if cfg!(target_os = "macos") {
        "⌘V        Paste URL to play\n⌘N        Open media URL"
    } else {
        "Ctrl+V   Paste URL to play\nCtrl+N   Open media URL"
    };
    body.child(section("Keyboard")).child(
        text(format!(
            "Space   Play or pause\n←  →     Seek five seconds\n↑  ↓       Adjust volume\n0 – 9    Jump by percentage\nF          Fullscreen\n{url_hint}"
        ))
        .font(fs(12.))
        .color(DIM),
    )
}

fn tracks_panel(d: &Deck) -> El {
    let session = d.source.identity();
    let mut body = col().w_full().gap(8.).child(section("Subtitles"));
    if let Some(status) = d.pending {
        return body
            .child(label(status))
            .child(chip("track-cancel", "Cancel", false).on_press(change(Deck::cancel)));
    }
    body = body.child(
        chip("media-load-sub", "Open SRT or WebVTT…", false).on_press_tx(
            move |_: &mut AppState, tx| {
                let source = session.clone();
                let options = FileDialogOptions {
                    title: "Open subtitles".into(),
                    ..Default::default()
                }
                .filter("Subtitles", &["srt", "vtt"]);
                tx.open_file(options, move |s: &mut AppState, result, _| {
                    if let Some(deck) = s
                        .explorer
                        .media
                        .deck_mut()
                        .filter(|d| d.source.identity() == source)
                    {
                        match result {
                            Ok(Some(path)) => deck.load(path),
                            Ok(None) => {}
                            Err(e) => deck.error = Some(e.to_string()),
                        }
                    }
                });
            },
        ),
    );
    if let Some(name) = &d.subtitle {
        body = body
            .child(label(name.clone()))
            .child(
                chip("media-sub-off", "Turn off subtitles", false)
                    .on_press(change(Deck::clear_subtitles)),
            )
            .child(section("Subtitle delay"))
            .child(
                row()
                    .center_y()
                    .justify_between()
                    .w_full()
                    .child(
                        chip("sub-earlier", "−", false)
                            .help("Show 100 ms earlier")
                            .on_press(change(|d| d.delay_ms -= 100)),
                    )
                    .child(label(format!("{:+} ms", d.delay_ms)))
                    .child(
                        chip("sub-later", "+", false)
                            .help("Show 100 ms later")
                            .on_press(change(|d| d.delay_ms += 100)),
                    ),
            );
    }
    if !d.source.is_local() {
        return body.child(
            text("Drop an .srt or .vtt file onto the player to load subtitles for this stream.")
                .font(fs(12.))
                .color(DIM)
                .wrap(),
        );
    }
    let Some(t) = &d.tracks else { return body };
    for (idx, name) in &t.subtitles {
        let idx = *idx;
        let caption = name.clone();
        body = body.child(
            chip(
                format!("sub-{idx}"),
                name,
                d.subtitle.as_ref() == Some(name),
            )
            .on_press(change(move |d| d.extract(idx, caption.clone()))),
        );
    }
    if t.audio.len() > 1 {
        body = body
            .child(section("Audio"))
            .child(
                text("Switching tracks prepares a temporary copy while playback continues.")
                    .font(fs(12.))
                    .color(DIM)
                    .wrap(),
            )
            .child(
                chip("audio-original", "Original", d.audio.is_none()).on_press(change(|d| {
                    if d.audio.is_some() {
                        d.switch(None)
                    }
                })),
            );
        for (idx, name) in &t.audio {
            let idx = *idx;
            body = body.child(
                chip(format!("audio-{idx}"), name, d.audio == Some(idx)).on_press(change(
                    move |d| {
                        if d.audio != Some(idx) {
                            d.audio_track(idx)
                        }
                    },
                )),
            );
        }
    }
    if !t.chapters.is_empty() {
        body = body.child(section("Chapters"));
        let now = d.player.as_ref().map_or(0., Player::time);
        let current = t.chapters.partition_point(|(at, _)| *at <= now);
        for (n, (at, name)) in t.chapters.iter().enumerate().take(256) {
            let at = *at;
            body = body.child(
                chip(
                    format!("chapter-{n}"),
                    &format!("{}   {name}", time_label(at)),
                    n + 1 == current,
                )
                .on_press(change(move |d| {
                    if let Some(p) = &d.player {
                        p.seek(at);
                    }
                })),
            );
        }
    }
    if t.subtitles.is_empty() && t.audio.len() < 2 && t.chapters.is_empty() {
        body = body.child(
            text("No additional tracks found. Embedded tracks require FFprobe and FFmpeg.")
                .font(fs(12.))
                .color(DIM)
                .wrap(),
        );
    }
    body
}

fn drawer(s: &AppState, d: &Deck, source: ViewerSource, kind: Panel) -> El {
    let title = match kind {
        Panel::Queue => match source {
            ViewerSource::Local(_) => format!("Queue  ·  {}", d.queue(s).len()),
            ViewerSource::Url(_) => format!("Playlist  ·  {}", s.explorer.media.url_queue.len()),
            ViewerSource::LocalExternal => "Queue  ·  1".into(),
        },
        Panel::Playback => "Playback".into(),
        Panel::Tracks => "Tracks & chapters".into(),
    };
    let mut pane = col()
        .w(266.)
        .h_full()
        .min_h(0.)
        .fill(BAR)
        .px(13.)
        .pb(12.)
        .gap(5.)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .h(40.)
                .child(text(title).font(fs_bold(14.)).color(INK))
                .child(
                    icon(
                        "media-panel-close",
                        "Close panel",
                        icons::x(14., DIM),
                        false,
                    )
                    .on_press(|s: &mut AppState| {
                        player::dismiss(s);
                    }),
                ),
        );
    if let Some(e) = &d.error {
        pane = pane.child(text(e.clone()).font(fs(12.)).color(ACCENT).wrap());
    }
    let list = match kind {
        Panel::Queue => match source {
            ViewerSource::Local(index) => {
                let count = d.queue(s).len();
                col()
                    .w_full()
                    .growth(rune::GrowthSpec::default())
                    .virtual_rows_version((index, s.explorer.generation, s.explorer.revision))
                    .virtual_rows(
                        count,
                        38.,
                        |_: &AppState, n| format!("media-item-{n}").into(),
                        move |s: &AppState, n| {
                            let Some(&i) =
                                s.explorer.media.deck().and_then(|d| d.queue(s).get(n))
                            else {
                                return el();
                            };
                            let title = s.explorer.entry(i).name.to_string();
                            row()
                                .w_full()
                                .h(38.)
                                .px(9.)
                                .radius(7.)
                                .center_y()
                                .gap(9.)
                                .role("button")
                                .focusable(true)
                                .label(&title)
                                .help(&title)
                                .fill(if i == index {
                                    with_alpha(ACCENT, 0.12)
                                } else {
                                    BAR
                                })
                                .hover(LIFT)
                                .child(label((n + 1).to_string()))
                                .child(
                                    text(title)
                                        .font(fs_medium(12.))
                                        .color(if i == index { ACCENT } else { INK })
                                        .min_w(0.)
                                        .grow(1.)
                                        .truncate(),
                                )
                                .on_press(move |s: &mut AppState| {
                                    if i != index {
                                        open(s, i);
                                    }
                                })
                        },
                    )
            }
            ViewerSource::Url(current_idx) => {
                let mut actions = row().w_full().gap(6.).pb(4.).child(
                    chip("media-queue-add", "+ Open URL…", false)
                        .grow(1.)
                        .on_press_tx(open_url_dialog),
                );
                if s.explorer.media.url_queue.len() > 1 {
                    actions = actions.child(chip("media-queue-clear", "Clear", false).on_press(
                        |s: &mut AppState| {
                            clear_url_queue_except_current(s);
                        },
                    ));
                }
                let mut items = col().w_full().gap(3.).child(actions);
                for (n, entry) in s.explorer.media.url_queue.iter().enumerate() {
                    let active = n == current_idx;
                    let host = url::url_host(&entry.url);
                    items = items.child(
                        row()
                            .key(format!("media-url-item-{n}"))
                            .w_full()
                            .h(46.)
                            .px(9.)
                            .radius(7.)
                            .center_y()
                            .gap(9.)
                            .role("button")
                            .focusable(true)
                            .label(&entry.title)
                            .help(&entry.url)
                            .fill(if active {
                                with_alpha(ACCENT, 0.12)
                            } else {
                                BAR
                            })
                            .hover(LIFT)
                            .child(label((n + 1).to_string()))
                            .child(
                                col()
                                    .min_w(0.)
                                    .grow(1.)
                                    .gap(2.)
                                    .child(
                                        text(entry.title.clone())
                                            .font(fs_medium(12.))
                                            .color(if active { ACCENT } else { INK })
                                            .min_w(0.)
                                            .truncate(),
                                    )
                                    .child(
                                        text(host)
                                            .font(fs(11.))
                                            .color(DIM)
                                            .min_w(0.)
                                            .truncate(),
                                    ),
                            )
                            .on_press(move |s: &mut AppState| {
                                if !active {
                                    open_url_at(s, n);
                                }
                            }),
                    );
                }
                items
            }
            ViewerSource::LocalExternal => col().w_full().gap(6.).child(
                row()
                    .w_full()
                    .h(38.)
                    .px(9.)
                    .radius(7.)
                    .center_y()
                    .gap(9.)
                    .fill(with_alpha(ACCENT, 0.12))
                    .child(label("1"))
                    .child(
                        text(d.source.title())
                            .font(fs_medium(12.))
                            .color(ACCENT)
                            .min_w(0.)
                            .grow(1.)
                            .truncate(),
                    ),
            ),
        },
        Panel::Playback => playback(d),
        Panel::Tracks => tracks_panel(d),
    };
    pane.child(
        col()
            .key(format!("media-panel-{}", kind as u8))
            .grow(1.)
            .w_full()
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .child(list),
    )
}

fn stage(s: &AppState, d: &Deck, source: ViewerSource, width: f32) -> El {
    let is_url = matches!(source, ViewerSource::Url(_));
    let mut stage = col()
        .key("media-stage")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .min_w(0.)
        .center()
        .fill(Color::BLACK)
        .clip_rounded(0.)
        .on_press(change(|d| {
            if let Some(p) = &d.player {
                toggle(p);
            }
        }))
        .on_double_press_tx(player::fullscreen);
    if s.explorer.media.immersive {
        stage = stage.on_pointer_move(change_motion);
    }
    if let Some(status) = d.resolving {
        let mut loading = stage
            .gap(10.)
            .child(
                el().size(76., 76.)
                    .radius(38.)
                    .fill(with_alpha(ACCENT, 0.12))
                    .center()
                    .child(icons::preview(32., ACCENT)),
            )
            .child(text(status).font(fs_bold(16.)).color(INK));
        if let Some(raw_url) = d.source.url() {
            loading = loading.child(
                text(raw_url.to_owned())
                    .max_w((width - 48.).clamp(120., 520.))
                    .font(fs(12.))
                    .color(DIM)
                    .truncate(),
            );
        }
        return loading.child(
            chip("media-resolve-cancel", "Cancel", false).on_press(change(Deck::cancel)),
        );
    }
    if let Some(reason) = &d.resolve_error {
        return error_stage(stage, source, is_url, reason, width);
    }
    let Some(p) = &d.player else {
        return stage;
    };
    if let PlayerState::Failed(reason) = p.state() {
        return error_stage(stage, source, is_url, &reason, width);
    }
    if p.is_audio() {
        let badge = match source {
            ViewerSource::Local(index) if index < s.explorer.order.len() => {
                s.explorer.entry(index).extension().to_uppercase()
            }
            _ => d.source.audio_badge(),
        };
        let mut audio_stage = stage
            .fill(Color {
                r: 0.003,
                g: 0.004,
                b: 0.008,
                a: 1.,
            })
            .gap(14.)
            .child(
                el().size(104., 104.)
                    .radius(52.)
                    .fill(with_alpha(ACCENT, 0.1))
                    .center()
                    .child(icons::svg_stroke(
                        "M6 11.5V4l7-2v8M6 6.5l7-2M6 11.5a2 2 0 1 1-4 0 2 2 0 1 1 4 0M13 10a2 2 0 1 1-4 0 2 2 0 1 1 4 0",
                        42.,
                        ACCENT,
                    )),
            )
            .child(
                text(d.source.audio_stem())
                    .max_w((width - 40.).max(70.))
                    .font(fs_bold(19.))
                    .color(INK)
                    .truncate(),
            )
            .child(label(badge));
        if p.state() == PlayerState::Loading && is_url {
            audio_stage = audio_stage.child(label("Buffering stream…"));
        }
        stage = audio_stage;
    } else {
        stage = stage.video(
            p,
            if d.fill {
                SurfaceFit::Fill
            } else {
                SurfaceFit::Fit
            },
        );
        if p.state() == PlayerState::Loading && p.natural_size().is_none() && is_url {
            stage = stage.child(
                row()
                    .px(14.)
                    .py(8.)
                    .radius(8.)
                    .fill(with_alpha(BAR, 0.85))
                    .child(
                        text("Loading stream…")
                            .font(fs_medium(13.))
                            .color(INK),
                    ),
            );
        }
    }
    if let Some(cue) = d.captions.at(p.time() - f64::from(d.delay_ms) / 1000.) {
        stage = stage.justify_end().pb(20.).child(
            col()
                .max_w((width * 0.92).max(80.))
                .px(10.)
                .py(5.)
                .radius(5.)
                .fill(with_alpha(Color::BLACK, 0.8))
                .child(
                    text(cue.to_owned())
                        .font(fs_medium((width * 0.024).clamp(16., 32.)))
                        .color(INK)
                        .wrap(),
                ),
        );
    }
    stage
}

fn error_stage(stage: El, source: ViewerSource, is_url: bool, reason: &str, width: f32) -> El {
    let mut actions = row().gap(8.).center_y();
    if is_url {
        actions = actions.child(
            chip("media-retry", "Retry", true).on_press(change(Deck::retry)),
        );
    }
    actions = actions.child(
        chip(
            "media-fallback",
            if is_url {
                "Open in browser"
            } else {
                "Open externally"
            },
            false,
        )
        .on_press(move |s: &mut AppState| open_external(s, source)),
    );
    if is_url {
        actions = actions.child(
            chip("media-try-other-url", "Open another URL", false).on_press_tx(open_url_dialog),
        );
    }
    stage
        .child(
            text(if is_url {
                "Unable to play this URL"
            } else {
                "Unable to play this file"
            })
            .font(fs_bold(17.))
            .color(INK),
        )
        .child(
            text(reason.to_owned())
                .max_w((width - 40.).clamp(100., 480.))
                .font(fs(13.))
                .color(DIM)
                .wrap()
                .py(10.),
        )
        .child(actions)
}

fn change_motion(s: &mut AppState, _: rune::PointerPress) {
    if let Some(d) = s.explorer.media.deck_mut() {
        d.motion();
    }
}

pub(super) fn view(s: &AppState, d: &Deck, source: ViewerSource, width: f32) -> El {
    let mut root = col()
        .key("media-viewer")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .fill(BAR);
    if d.hidden && s.explorer.media.immersive {
        return root.child(stage(s, d, source, width));
    }
    let mut middle = row().w_full().grow(1.).min_h(0.);
    let remaining = width - if d.panel.is_some() { 266. } else { 0. };
    if remaining > 180. || d.panel.is_none() {
        middle = middle.child(
            col()
                .grow(1.)
                .min_w(0.)
                .h_full()
                .child(stage(s, d, source, remaining)),
        );
    }
    if let Some(panel) = d.panel {
        middle = middle.child(drawer(s, d, source, panel));
    }
    root = root.child(header(s, d, source, width)).child(middle);
    root.child(transport(d, width))
}
