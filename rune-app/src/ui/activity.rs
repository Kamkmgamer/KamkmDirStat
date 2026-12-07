//! Live Activity dashboard matching the original KamkmDirStat layout:
//! - OS header with privilege badge, uptime, and icon actions
//! - 4 KPI sparkline cards (CPU, Memory, GPU, Network) with single-line headers & gradient fills
//! - Processor card (Total/User/Kernel/Uptime + per-core mini sparkline grid)
//! - Memory card (segmented bar, legend, KVs, Swap/Committed meter)
//! - Graphics card (GPU name, Use & Memory bars, Temp/Power/Vendor)
//! - Network interfaces table (Interface, In, Out, Received, Sent)
//! - Sortable, filterable Processes table

use crate::backend::drives;
use crate::backend::monitor::SPARK_LEN;
use crate::format::{format_bytes, format_count, format_duration, format_rate};
use crate::theme::{Palette, with_alpha};
use crate::ui::icons;
use crate::ui::state::{AppState, ConfirmAction, MachineTab, ProcSortCol};
use crate::ui::{fs, fs_bold, fs_medium, h_div};
use rune::{Color, El, LineCap, ScrollSpec, Shape, ShapeGradient, canvas, col, el, row, text, text_input};

fn sparkline_single(values: &[f32], max_val: f32, line_col: Color, border_col: Color, height: f32) -> El {
    let w = 260.0f32;
    let h = height;
    let mut shape = Shape::new().view_box(w, h);
    // Faint horizontal midline
    let mid_y = (h * 0.5).round() + 0.5;
    let mut x = 0.0f32;
    while x < w {
        shape = shape.line([x, mid_y], [(x + 2.5).min(w), mid_y], 1.0, LineCap::Butt, border_col);
        x += 6.0;
    }

    if !values.is_empty() {
        let top_max = max_val.max(1.0);
        let step = w / (SPARK_LEN - 1) as f32;
        let off = SPARK_LEN.saturating_sub(values.len());
        let mut line = Vec::with_capacity(values.len());
        let mut area = Vec::with_capacity(values.len() + 2);
        let first_x = off as f32 * step;
        let last_x = (off + values.len() - 1) as f32 * step;
        area.push([first_x, h]);
        for (i, &v) in values.iter().enumerate() {
            let px = (off + i) as f32 * step;
            let py = h - 1.5 - ((v / top_max).clamp(0.0, 1.0) * (h - 6.0));
            line.push([px, py]);
            area.push([px, py]);
        }
        area.push([last_x, h]);
        let grad = ShapeGradient::vertical(with_alpha(line_col, 0.26), with_alpha(line_col, 0.0));
        if values.len() >= 2 {
            shape = shape.fill_gradient(area, grad).stroke(line, 1.5, line_col);
        }
    }
    canvas(shape).w_full().h(height)
}

fn sparkline_dual(rx: &[f32], tx: &[f32], max_val: f32, col1: Color, col2: Color, border_col: Color, height: f32) -> El {
    let w = 260.0f32;
    let h = height;
    let mut shape = Shape::new().view_box(w, h);
    let mid_y = (h * 0.5).round() + 0.5;
    let mut x = 0.0f32;
    while x < w {
        shape = shape.line([x, mid_y], [(x + 2.5).min(w), mid_y], 1.0, LineCap::Butt, border_col);
        x += 6.0;
    }

    let top_max = max_val.max(1024.0);
    let step = w / (SPARK_LEN - 1) as f32;
    let draw_series = |mut sh: Shape, vals: &[f32], col: Color| -> Shape {
        if vals.len() < 2 {
            return sh;
        }
        let off = SPARK_LEN.saturating_sub(vals.len());
        let mut line = Vec::with_capacity(vals.len());
        for (i, &v) in vals.iter().enumerate() {
            let px = (off + i) as f32 * step;
            let py = h - 1.5 - ((v / top_max).clamp(0.0, 1.0) * (h - 6.0));
            line.push([px, py]);
        }
        sh = sh.stroke(line, 1.5, col);
        sh
    };
    shape = draw_series(shape, rx, col1);
    shape = draw_series(shape, tx, col2);
    canvas(shape).w_full().h(height)
}

#[allow(clippy::too_many_arguments)]
/// A fixed-width table cell whose content sits at the right edge, like the original's numeric columns.
fn num_cell(content: El, w: f32) -> El {
    row().w(w).justify_end().child(content)
}

fn kpi_card(
    key: &str,
    icon: El,
    title: &str,
    big: El,
    sub: String,
    chart: El,
    p: Palette,
) -> El {
    let mut head = row()
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(6.0)
        .gap(6.0)
        .center_y()
        .child(icon);
    if !title.is_empty() {
        head = head.child(text(title).font(fs_medium(12.0)).color(p.text_muted));
    }
    head = head
        .child(big)
        .child(text(sub).font(fs(11.5)).color(p.text_muted).grow(1.0).truncate());
    col()
        .key(key.to_string())
        .grow(1.0)
        .min_w(0.0)
        .h(156.0)
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(head)
        .child(el().grow(1.0))
        .child(chart)
}

fn panel_card(icon: El, title: &str, subtitle: Option<String>, right: Option<El>, body: El, p: Palette) -> El {
    let mut head_left = row()
        .gap(7.0)
        .center_y()
        .grow(1.0)
        .min_w(0.0)
        .child(icon)
        .child(text(title).font(fs_bold(12.5)).color(p.text));
    if let Some(sub) = subtitle {
        head_left = head_left.child(text(sub).font(fs(12.0)).color(p.text_muted).truncate());
    }
    let mut head = row()
        .w_full()
        .h(40.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .child(head_left);
    if let Some(r) = right {
        head = head.child(r);
    }

    col()
        .grow(1.0)
        .min_w(0.0)
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(head)
        .child(h_div(p.border))
        .child(body)
}

fn kv_col(label: &str, value: String, p: Palette) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(text(label).font(fs(11.5)).color(p.text_muted))
        .child(text(value).font(fs_bold(13.0)).color(p.text).truncate())
}

fn meter_line(label: &str, frac: f32, right_text: String, p: Palette) -> El {
    let f = frac.clamp(0.0, 1.0);
    row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(text(label).font(fs(12.0)).color(p.text_muted).w(72.0))
        .child(
            row()
                .grow(1.0)
                .h(6.0)
                .radius(3.0)
                .fill(p.border)
                .clip_rounded(3.0)
                .child(el().grow(f.max(0.001)).h_full().radius(3.0).fill(p.chart1))
                .child(el().grow((1.0 - f).max(0.001)).h_full()),
        )
        .child(text(right_text).font(fs(12.0)).color(p.text_muted))
}

fn key_chip(color: Color, label: String, p: Palette) -> El {
    row()
        .gap(5.0)
        .center_y()
        .child(el().size(8.0, 8.0).radius(2.0).fill(color))
        .child(text(label).font(fs(11.5)).color(p.text_muted))
}

fn per_core_grid(per_core: &[f32], ring: &[std::collections::VecDeque<f32>], p: Palette) -> El {
    let n = per_core.len();
    if n == 0 {
        return el();
    }
    let cols = if n <= 4 {
        n
    } else if n <= 16 {
        4
    } else {
        8
    };
    let mut grid = col().w_full().gap(8.0);
    let mut idx = 0;
    while idx < n {
        let mut r = row().w_full().gap(8.0);
        for _ in 0..cols {
            if idx < n {
                let pct = per_core[idx];
                let series: Vec<f32> = ring
                    .get(idx)
                    .map(|q| q.iter().copied().collect())
                    .unwrap_or_else(|| vec![pct]);
                let cell = col()
                    .grow(1.0)
                    .min_w(0.0)
                    .h(95.0)
                    .radius(6.0)
                    .fill(p.surface_raised)
                    .border(1.0, p.border)
                    .clip_rounded(6.0)
                    .child(
                        row()
                            .w_full()
                            .px(8.0)
                            .pt(5.0)
                            .pb(2.0)
                            .justify_between()
                            .center_y()
                            .child(text(format!("CPU {idx}")).font(fs(10.5)).color(p.text_muted))
                            .child(
                                text(format!("{pct:.0}%"))
                                    .font(fs_bold(10.5))
                                    .color(if pct >= 90.0 { p.warning_fg } else { p.text }),
                            ),
                    )
                    .child(sparkline_single(&series, 100.0, p.chart1, p.border, 50.0));
                r = r.child(cell);
                idx += 1;
            } else {
                r = r.child(el().grow(1.0));
            }
        }
        grid = grid.child(r);
    }
    grid
}

fn icon_btn(key: &str, label: &str, icon: El, p: Palette) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .fill(Color::TRANSPARENT)
        .hover(p.hover)
        .child(icon)
}

pub fn view(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();

    let host_title = ws
        .monitor_sample
        .as_ref()
        .map(|m| {
            if !m.os_name.is_empty() {
                m.os_name.clone()
            } else {
                m.host_name.clone()
            }
        })
        .unwrap_or_else(|| match s.machine_tab {
            MachineTab::Local => "This PC".into(),
            MachineTab::Remote => {
                if s.ssh.host.trim().is_empty() {
                    "SSH server".into()
                } else {
                    s.ssh.host.trim().to_string()
                }
            }
        });

    let sub_text = if let Some(m) = &ws.monitor_sample {
        let updated = chrono::Local::now().format("%-I:%M:%S %p").to_string();
        if m.uptime_secs > 0 {
            format!("up {} · updated {}", format_duration(m.uptime_secs), updated)
        } else {
            format!("updated {updated}")
        }
    } else if ws.monitor_running {
        "Connecting…".into()
    } else if let Some(err) = &ws.monitor_error {
        err.clone()
    } else {
        "Not monitoring.".into()
    };

    let priv_label = if s.is_elevated { "Administrator" } else { "Standard user" };
    let priv_badge = row()
        .h(20.0)
        .px(7.0)
        .center_y()
        .radius(4.0)
        .fill(if s.is_elevated { p.accent_surface } else { p.surface_raised })
        .border(1.0, if s.is_elevated { Color::TRANSPARENT } else { p.border })
        .child(
            text(priv_label)
                .font(fs_medium(11.0))
                .color(if s.is_elevated { p.accent_text } else { p.text_muted }),
        );

    let mut head_actions = row().gap(2.0).center_y();
    if cfg!(windows) && !s.is_elevated && s.machine_tab == MachineTab::Local {
        head_actions = head_actions.child(
            icon_btn(
                "btn-act-elevate",
                "Restart as administrator",
                icons::shield(15.0, p.text_muted),
                p,
            )
            .on_press(|s: &mut AppState| match drives::launch_elevated() {
                Ok(()) => std::process::exit(0),
                Err(e) => s.notice = Some(e),
            }),
        );
    }
    if ws.monitor_sample.is_some() {
        let editing = s.layout_editing;
        let mut b = icon_btn(
            "btn-layout",
            if editing { "Done customizing" } else { "Customize layout" },
            icons::layout(15.0, if editing { p.text } else { p.text_muted }),
            p,
        )
        .checked(editing)
        .on_press(|s: &mut AppState| s.layout_editing = !s.layout_editing);
        if editing {
            b = b.fill(p.hover);
        }
        head_actions = head_actions.child(b);
    }
    head_actions = head_actions.child(
        icon_btn(
            "btn-toggle-monitor",
            if ws.monitor_running { "Stop monitoring" } else { "Start monitoring" },
            if ws.monitor_running {
                icons::stop(15.0, p.text_muted)
            } else {
                icons::pulse(15.0, p.accent_text)
            },
            p,
        )
        .on_press(|s: &mut AppState| {
            if s.active_ws().monitor_running {
                s.stop_active_monitor();
            } else if s.machine_tab == MachineTab::Local {
                s.start_local_monitor();
            } else {
                s.start_remote_monitor();
            }
        }),
    );

    let head = row()
        .w_full()
        .px(16.0)
        .pt(14.0)
        .pb(4.0)
        .justify_between()
        .center_y()
        .child(
            col()
                .gap(2.0)
                .child(
                    row()
                        .gap(9.0)
                        .center_y()
                        .child(text(host_title).font(fs_bold(16.0)).color(p.text))
                        .child(priv_badge),
                )
                .child(text(sub_text).font(fs(12.0)).color(p.text_muted)),
        )
        .child(head_actions);

    let Some(sample) = &ws.monitor_sample else {
        return col()
            .grow(1.0)
            .h_full()
            .min_h(0.0)
            .min_w(0.0)
            .fill(p.canvas)
            .child(head)
            .child(
                col()
                    .w_full()
                    .grow(1.0)
                    .center()
                    .gap(6.0)
                    .child(text("Watch what the computer is doing").font(fs_bold(16.0)).color(p.text))
                    .child(
                        text("Live CPU, memory, GPU and network.")
                            .font(fs(12.5))
                            .color(p.text_muted),
                    ),
            );
    };

    let cpu_series: Vec<f32> = ws.monitor_ring.cpu.iter().copied().collect();
    let mem_series: Vec<f32> = ws.monitor_ring.mem.iter().copied().collect();
    let gpu_series: Vec<f32> = ws.monitor_ring.gpu.iter().copied().collect();
    let rx_series: Vec<f32> = ws.monitor_ring.net_rx.iter().copied().collect();
    let tx_series: Vec<f32> = ws.monitor_ring.net_tx.iter().copied().collect();
    let net_max = rx_series
        .iter()
        .chain(tx_series.iter())
        .copied()
        .fold(1024.0f32, f32::max);

    let mem_pct = if sample.mem_total > 0 {
        (sample.mem_used as f32 / sample.mem_total as f32) * 100.0
    } else {
        0.0
    };

    // Every section, keyed as the original's `activityLayout` names them; laid out below.
    let mut cards: Vec<(&'static str, El)> = Vec::new();
    cards.push((
        "tile-cpu",
        kpi_card(
            "kpi-cpu",
            icons::cpu(15.0, p.text_faint),
            "CPU",
            text(format!("{:.0}%", sample.cpu_pct)).font(fs_bold(18.0)).color(p.text),
            format!("{} logical processors", sample.per_core.len()),
            sparkline_single(&cpu_series, 100.0, p.chart1, p.border, 86.0),
            p,
        ),
    ));
    cards.push((
        "tile-mem",
        kpi_card(
            "kpi-mem",
            icons::mem(15.0, p.text_faint),
            "Memory",
            text(format!("{mem_pct:.0}%")).font(fs_bold(18.0)).color(p.text),
            format!("{} of {} in use", format_bytes(sample.mem_used), format_bytes(sample.mem_total)),
            sparkline_single(&mem_series, 100.0, p.chart1, p.border, 86.0),
            p,
        ),
    ));

    if let Some(gpu) = sample.gpus.first() {
        let vram_bytes = gpu.mem_used_mb * 1024 * 1024;
        cards.push(("tile-gpu", kpi_card(
            "kpi-gpu",
            icons::gpu(15.0, p.text_faint),
            "GPU",
            text(format!("{:.0}%", gpu.util_pct)).font(fs_bold(18.0)).color(p.text),
            format!("{} · {} VRAM", gpu.name, format_bytes(vram_bytes)),
            sparkline_single(&gpu_series, 100.0, p.chart1, p.border, 86.0),
            p,
        )));
    }

    let net_big = row()
        .gap(6.0)
        .center_y()
        .child(
            row()
                .gap(2.0)
                .center_y()
                .child(text("↓").font(fs_bold(13.0)).color(p.chart1))
                .child(text(format_rate(sample.net_rx_bps)).font(fs_bold(13.5)).color(p.text)),
        )
        .child(
            row()
                .gap(2.0)
                .center_y()
                .child(text("↑").font(fs_bold(13.0)).color(p.chart2))
                .child(text(format_rate(sample.net_tx_bps)).font(fs_bold(13.5)).color(p.text)),
        );
    cards.push(("tile-net", kpi_card(
        "kpi-net",
        icons::net(15.0, p.text_faint),
        "",
        net_big,
        format!("{} interfaces", sample.interfaces.len()),
        sparkline_dual(&rx_series, &tx_series, net_max, p.chart1, p.chart2, p.border, 86.0),
        p,
    )));

    // Processor panel
    let cpu_body = col()
        .w_full()
        .padding(14.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .gap(14.0)
                .child(kv_col("Total", format!("{:.0}%", sample.cpu_pct), p))
                .child(kv_col("User", format!("{:.0}%", sample.cpu_user_pct), p))
                .child(kv_col(
                    if cfg!(windows) { "Kernel" } else { "System" },
                    format!("{:.0}%", sample.cpu_kernel_pct),
                    p,
                ))
                .child(kv_col(
                    "Uptime",
                    if sample.uptime_secs > 0 {
                        format_duration(sample.uptime_secs)
                    } else {
                        "—".into()
                    },
                    p,
                )),
        )
        .child(per_core_grid(&sample.per_core, &ws.monitor_ring.per_core, p));

    let cpu_panel = panel_card(
        icons::cpu(15.0, p.text_faint),
        "Processor",
        Some(sample.cpu_brand.clone()),
        None,
        cpu_body,
        p,
    );

    // Memory panel
    let mem_used_f = if sample.mem_total > 0 {
        (sample.mem_used as f32 / sample.mem_total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mem_cache_f = if sample.mem_total > 0 {
        (sample.mem_cached as f32 / sample.mem_total as f32).clamp(0.0, 1.0 - mem_used_f)
    } else {
        0.0
    };
    let mem_free_f = (1.0 - mem_used_f - mem_cache_f).max(0.0);
    let mem_free_bytes = sample
        .mem_total
        .saturating_sub(sample.mem_used)
        .saturating_sub(sample.mem_cached);
    let swap_frac = if sample.swap_total > 0 {
        sample.swap_used as f32 / sample.swap_total as f32
    } else {
        0.0
    };

    let mem_body = col()
        .w_full()
        .padding(14.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .h(6.0)
                .gap(2.0)
                .radius(3.0)
                .fill(p.border)
                .clip_rounded(3.0)
                .child(el().grow(mem_used_f.max(0.001)).h_full().radius(3.0).fill(p.chart1))
                .child(el().grow(mem_cache_f.max(0.001)).h_full().radius(3.0).fill(p.chart2))
                .child(el().grow(mem_free_f.max(0.001)).h_full()),
        )
        .child(
            row()
                .w_full()
                .gap(14.0)
                .child(key_chip(p.chart1, format!("In use {}", format_bytes(sample.mem_used)), p))
                .child(key_chip(
                    p.chart2,
                    format!(
                        "{} {}",
                        if cfg!(windows) { "Standby" } else { "Cache" },
                        format_bytes(sample.mem_cached)
                    ),
                    p,
                ))
                .child(key_chip(p.border_strong, format!("Free {}", format_bytes(mem_free_bytes)), p)),
        )
        .child(
            row()
                .w_full()
                .gap(14.0)
                .child(kv_col("Total", format_bytes(sample.mem_total), p))
                .child(kv_col("Available", format_bytes(sample.mem_available), p))
                .child(kv_col("Swap", format_bytes(sample.swap_used), p)),
        )
        .child(if sample.swap_total > 0 {
            meter_line(
                if cfg!(windows) { "Committed" } else { "Swap" },
                swap_frac,
                format!("{} of {}", format_bytes(sample.swap_used), format_bytes(sample.swap_total)),
                p,
            )
        } else {
            text("No swap").font(fs(12.0)).color(p.text_muted)
        });

    let mem_panel = panel_card(icons::mem(15.0, p.text_faint), "Memory", None, None, mem_body, p);

    cards.push(("cpu", cpu_panel));
    cards.push(("mem", mem_panel));

    // Lower 2-column row: Graphics + Network interfaces
    if !sample.gpus.is_empty() {
        let mut gpu_body = col().w_full().padding(14.0).gap(12.0);
        for (gi, g) in sample.gpus.iter().enumerate() {
            if gi > 0 {
                gpu_body = gpu_body.child(h_div(p.border));
            }
            let mem_used_b = g.mem_used_mb * 1024 * 1024;
            let mem_tot_b = g.mem_total_mb * 1024 * 1024;
            let mem_f = if g.mem_total_mb > 0 {
                g.mem_used_mb as f32 / g.mem_total_mb as f32
            } else {
                0.0
            };
            let temp_str = g
                .temp_c
                .filter(|&t| t > 0.0)
                .map(|t| format!("{t:.0} °C"))
                .unwrap_or_else(|| "—".into());
            let power_str = g
                .power_w
                .map(|w| format!("{w:.0} W"))
                .unwrap_or_else(|| "—".into());
            let vendor_str = if g.vendor.is_empty() { "—".into() } else { g.vendor.clone() };
            gpu_body = gpu_body
                .child(text(g.name.clone()).font(fs_bold(12.5)).color(p.text))
                .child(meter_line("Use", g.util_pct / 100.0, format!("{:.0}%", g.util_pct), p))
                .child(meter_line(
                    "Memory",
                    mem_f,
                    format!("{} of {}", format_bytes(mem_used_b), format_bytes(mem_tot_b)),
                    p,
                ))
                .child(
                    row()
                        .w_full()
                        .gap(14.0)
                        .child(kv_col("Temperature", temp_str, p))
                        .child(kv_col("Power", power_str, p))
                        .child(kv_col("Vendor", vendor_str, p)),
                );
        }
        cards.push(("gpu", panel_card(
            icons::gpu(15.0, p.text_faint),
            "Graphics",
            None,
            None,
            gpu_body,
            p,
        )));
    }

    let mut net_body = col().w_full().padding(14.0).gap(0.0);
    if sample.interfaces.is_empty() {
        net_body = net_body.child(text("No network interfaces reported.").font(fs(12.0)).color(p.text_muted));
    } else {
        net_body = net_body.child(
            row()
                .w_full()
                .pb(7.0)
                .gap(10.0)
                .child(text("Interface").font(fs_medium(11.5)).color(p.text).grow(1.0))
                .child(num_cell(text("In").font(fs_medium(11.5)).color(p.text_muted), 74.0))
                .child(num_cell(text("Out").font(fs_medium(11.5)).color(p.text_muted), 74.0))
                .child(num_cell(text("Received").font(fs_medium(11.5)).color(p.text_muted), 72.0))
                .child(num_cell(text("Sent").font(fs_medium(11.5)).color(p.text_muted), 72.0)),
        );
        for iface in sample.interfaces.iter().take(6) {
            net_body = net_body.child(h_div(p.border)).child(
                row()
                    .w_full()
                    .py(6.0)
                    .gap(10.0)
                    .center_y()
                    .child(text(iface.name.clone()).font(fs(12.0)).color(p.text).grow(1.0).truncate())
                    .child(num_cell(text(format_rate(iface.rx_bps)).font(fs(12.0)).color(p.text_muted), 74.0))
                    .child(num_cell(text(format_rate(iface.tx_bps)).font(fs(12.0)).color(p.text_muted), 74.0))
                    .child(num_cell(text(format_bytes(iface.total_rx)).font(fs(12.0)).color(p.text_muted), 72.0))
                    .child(num_cell(text(format_bytes(iface.total_tx)).font(fs(12.0)).color(p.text_muted), 72.0)),
            );
        }
    }
    cards.push(("net", panel_card(
        icons::net(15.0, p.text_faint),
        "Network interfaces",
        None,
        None,
        net_body,
        p,
    )));

    // Processes panel
    let filter_q = s.proc_filter_edit.text.trim().to_ascii_lowercase();
    let mut procs: Vec<_> = sample
        .processes
        .iter()
        .filter(|pr| {
            filter_q.is_empty()
                || pr.name.to_ascii_lowercase().contains(&filter_q)
                || pr.user.to_ascii_lowercase().contains(&filter_q)
                || pr.pid.to_string().contains(&filter_q)
        })
        .cloned()
        .collect();
    match s.proc_sort {
        ProcSortCol::Cpu => procs.sort_by(|a, b| {
            b.cpu_pct
                .partial_cmp(&a.cpu_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.mem_bytes.cmp(&a.mem_bytes))
        }),
        ProcSortCol::Memory => procs.sort_by(|a, b| b.mem_bytes.cmp(&a.mem_bytes)),
        ProcSortCol::Name => procs.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
        ProcSortCol::Pid => procs.sort_by(|a, b| a.pid.cmp(&b.pid)),
    }
    if !s.proc_sort_desc {
        procs.reverse();
    }

    let sort_hdr = |label: &str, col_id: ProcSortCol, w: f32| {
        let active = s.proc_sort == col_id;
        let arrow = if active {
            if s.proc_sort_desc { " ▼" } else { " ▲" }
        } else {
            ""
        };
        text(format!("{label}{arrow}"))
            .font(fs_medium(11.5))
            .color(if active { p.text } else { p.text_muted })
            .w(w)
            .on_press(move |s: &mut AppState| {
                if s.proc_sort == col_id {
                    s.proc_sort_desc = !s.proc_sort_desc;
                } else {
                    s.proc_sort = col_id;
                    s.proc_sort_desc = true;
                }
            })
    };

    let mut proc_rows = col().w_full();
    for proc in procs.iter().take(60) {
        let pid = proc.pid;
        let name_end = proc.name.clone();
        let name_force = proc.name.clone();
        let user_str = if proc.user.is_empty() { "—".into() } else { proc.user.clone() };
        let row_el = col().w_full().child(
            row()
                .key(format!("proc-{pid}"))
                .w_full()
                .h(36.0)
                .px(14.0)
                .gap(10.0)
                .center_y()
                .hover(p.hover)
                .child(text(proc.name.clone()).font(fs(12.5)).color(p.text).grow(1.0).truncate())
                .child(text(format!("{pid}")).font(fs(12.0)).color(p.text_muted).w(70.0))
                .child(text(user_str).font(fs(12.0)).color(p.text_muted).w(96.0).truncate())
                .child(text(format!("{:.1}%", proc.cpu_pct)).font(fs(12.0)).color(p.text).w(66.0))
                .child(text(format_bytes(proc.mem_bytes)).font(fs(12.0)).color(p.text).w(90.0))
                .child(
                    row()
                        .w(116.0)
                        .gap(6.0)
                        .center_y()
                        .child(
                            row()
                                .h(24.0)
                                .px(8.0)
                                .center_y()
                                .radius(5.0)
                                .border(1.0, p.border)
                                .hover(p.surface_raised)
                                .on_press(move |s: &mut AppState| {
                                    s.confirm = Some(ConfirmAction::EndProcess {
                                        pid,
                                        name: name_end.clone(),
                                        force: false,
                                    });
                                })
                                .child(text("End").font(fs(11.0)).color(p.text_muted)),
                        )
                        .child(
                            row()
                                .h(24.0)
                                .px(8.0)
                                .center_y()
                                .radius(5.0)
                                .border(1.0, p.border)
                                .hover(p.error_surface)
                                .on_press(move |s: &mut AppState| {
                                    s.confirm = Some(ConfirmAction::EndProcess {
                                        pid,
                                        name: name_force.clone(),
                                        force: true,
                                    });
                                })
                                .child(text("Force").font(fs(11.0)).color(p.error_fg)),
                        ),
                ),
        ).child(h_div(p.border));
        proc_rows = proc_rows.child(row_el);
    }

    let proc_filter_box = row()
        .w(220.0)
        .h(28.0)
        .px(8.0)
        .gap(7.0)
        .center_y()
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .child(icons::search(14.0, p.text_faint))
        .child(
            text_input(&s.proc_filter_edit, fs(12.0))
                .key("input-proc-filter")
                .label("Filter processes")
                .single_line()
                .w_full()
                .placeholder("Filter by name, user or PID", p.text_faint)
                .color(p.text)
                .on_edit(|s: &mut AppState| &mut s.proc_filter_edit),
        );

    let proc_sub = if sample.total_process_count > 0 {
        format!(
            "Top {} of {}",
            format_count(sample.processes.len()),
            format_count(sample.total_process_count)
        )
    } else {
        format!("{}", procs.len())
    };

    let proc_body = col()
        .w_full()
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(14.0)
                .gap(10.0)
                .center_y()
                .fill(p.surface_raised)
                .child(sort_hdr("Name", ProcSortCol::Name, 160.0).grow(1.0))
                .child(sort_hdr("PID", ProcSortCol::Pid, 70.0))
                .child(text("User").font(fs_medium(11.5)).color(p.text_muted).w(96.0))
                .child(sort_hdr("CPU", ProcSortCol::Cpu, 66.0))
                .child(sort_hdr("Memory", ProcSortCol::Memory, 90.0))
                .child(el().w(116.0)),
        )
        .child(h_div(p.border))
        .child(proc_rows);

    cards.push(("procs", panel_card(
        icons::list(15.0, p.text_faint),
        "Processes",
        Some(proc_sub),
        Some(proc_filter_box),
        proc_body,
        p,
    )));

    let mut content = col().w_full().px(16.0).py(10.0).gap(12.0);
    if let Some(msg) = &s.notice {
        content = content.child(
            row()
                .w_full()
                .px(12.0)
                .py(8.0)
                .justify_between()
                .center_y()
                .radius(8.0)
                .fill(p.surface)
                .border(1.0, p.border)
                .child(text(msg.clone()).font(fs(12.5)).color(p.text_muted))
                .child(
                    text("Dismiss")
                        .font(fs(11.5))
                        .color(p.accent_text)
                        .on_press(|s: &mut AppState| s.notice = None),
                ),
        );
    }
    if s.layout_editing {
        content = content.child(layout_bar(s, p));
    }
    content = content.child(dashboard(s, cards, !sample.gpus.is_empty(), p));

    col()
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(p.canvas)
        .child(head)
        .child(content.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

// ---- Section layout, as the original's ui/layout.js ----

/// The sections in their default order.
pub const CARD_IDS: [&str; 9] = ["tile-cpu", "tile-mem", "tile-gpu", "tile-net", "cpu", "mem", "gpu", "net", "procs"];

pub fn card_title(id: &str) -> &'static str {
    match id {
        "tile-cpu" => "CPU usage",
        "tile-mem" => "Memory usage",
        "tile-gpu" => "GPU usage",
        "tile-net" => "Network traffic",
        "cpu" => "Processor",
        "mem" => "Memory",
        "gpu" => "Graphics",
        "net" => "Network interfaces",
        _ => "Processes",
    }
}

/// Columns of 12 a section spans by default, so each row is full with or without a GPU.
fn card_span(id: &str, has_gpu: bool) -> u32 {
    match id {
        "tile-cpu" | "tile-mem" | "tile-net" => {
            if has_gpu { 3 } else { 4 }
        }
        "tile-gpu" => 3,
        "net" => {
            if has_gpu { 6 } else { 12 }
        }
        "procs" => 12,
        _ => 6,
    }
}

/// The saved order with unknown sections dropped and new ones added at the end.
pub fn card_order(s: &AppState) -> Vec<&'static str> {
    let saved = &s.settings.activity_layout.order;
    let mut order: Vec<&'static str> =
        saved.iter().filter_map(|id| CARD_IDS.iter().copied().find(|c| c == id)).collect();
    for id in CARD_IDS {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    order
}

fn is_hidden(s: &AppState, id: &str) -> bool {
    s.settings.activity_layout.hidden.iter().any(|h| h == id)
}

/// Sections on screen, in order: those the machine has (GPU ones only with a GPU), not hidden.
pub fn visible_cards(s: &AppState) -> Vec<&'static str> {
    let has_gpu = s.active_ws().monitor_sample.as_ref().is_some_and(|m| !m.gpus.is_empty());
    card_order(s)
        .into_iter()
        .filter(|id| has_gpu || !matches!(*id, "tile-gpu" | "gpu"))
        .filter(|id| !is_hidden(s, id))
        .collect()
}

/// Moves a section one place earlier (`step` -1) or later (+1) among the visible ones.
pub fn move_card(s: &mut AppState, id: &str, step: i32) {
    let visible = visible_cards(s);
    let Some(i) = visible.iter().position(|v| *v == id) else { return };
    let j = i as i32 + step;
    if j < 0 || j as usize >= visible.len() {
        return;
    }
    let other = visible[j as usize];
    let mut order = card_order(s);
    let (Some(a), Some(b)) = (order.iter().position(|v| *v == id), order.iter().position(|v| *v == other)) else {
        return;
    };
    order.swap(a, b);
    s.settings.activity_layout.order = order.into_iter().map(String::from).collect();
    s.save_prefs();
}

pub fn hide_card(s: &mut AppState, id: &str) {
    if !is_hidden(s, id) {
        s.settings.activity_layout.hidden.push(id.to_string());
        s.save_prefs();
    }
}

pub fn reveal_card(s: &mut AppState, id: &str) {
    s.settings.activity_layout.hidden.retain(|h| h != id);
    s.save_prefs();
}

pub fn reset_layout(s: &mut AppState) {
    s.settings.activity_layout = Default::default();
    s.save_prefs();
}

fn tool_btn(key: String, label: String, icon: El, enabled: bool, p: Palette) -> El {
    let b = row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(enabled)
        .size(26.0, 24.0)
        .center()
        .radius(4.0)
        .child(icon);
    if enabled { b.hover(p.hover) } else { b.opacity(0.35) }
}

/// The small toolbar in a section's top-right corner while the layout is being edited.
fn card_tools(id: &'static str, first: bool, last: bool, p: Palette) -> El {
    let title = card_title(id);
    let mut earlier = tool_btn(
        format!("card-earlier-{id}"),
        format!("Move {title} earlier"),
        icons::chev_left(14.0, p.text_muted),
        !first,
        p,
    );
    if !first {
        earlier = earlier.on_press(move |s: &mut AppState| move_card(s, id, -1));
    }
    let mut later = tool_btn(
        format!("card-later-{id}"),
        format!("Move {title} later"),
        icons::chev_right(14.0, p.text_muted),
        !last,
        p,
    );
    if !last {
        later = later.on_press(move |s: &mut AppState| move_card(s, id, 1));
    }
    let hide = tool_btn(format!("card-hide-{id}"), format!("Hide {title}"), icons::eye_off(14.0, p.text_muted), true, p)
        .on_press(move |s: &mut AppState| hide_card(s, id));
    row()
        .padding(2.0)
        .gap(1.0)
        .radius(6.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(2.0, 10.0, Color { r: 0.0, g: 0.0, b: 0.0, a: 0.18 })
        .child(earlier)
        .child(later)
        .child(hide)
}

/// Lays the visible sections out in rows of 12 columns, each as wide as its default span, as
/// the original's grid places them: a row ends where the next section doesn't fit.
fn dashboard(s: &AppState, cards: Vec<(&'static str, El)>, has_gpu: bool, p: Palette) -> El {
    let mut cards: Vec<Option<(&'static str, El)>> = cards.into_iter().map(Some).collect();
    let visible = visible_cards(s);
    let mut grid = col().key("dash").w_full().gap(12.0);
    let mut line = row().w_full().gap(12.0);
    let mut used = 0;
    for (i, id) in visible.iter().enumerate() {
        let Some((_, card)) =
            cards.iter_mut().find(|c| c.as_ref().is_some_and(|(k, _)| k == id)).and_then(Option::take)
        else {
            continue;
        };
        let span = card_span(id, has_gpu);
        if used > 0 && used + span > 12 {
            grid = grid.child(line);
            line = row().w_full().gap(12.0);
            used = 0;
        }
        used += span;
        let mut cell = el().key(format!("card-{id}")).grow(span as f32).min_w(0.0).child(card.w_full());
        if s.layout_editing {
            cell = cell.child(
                row()
                    .absolute(0.0, 0.0)
                    .w_full()
                    .pt(7.0)
                    .pr(7.0)
                    .justify_end()
                    .child(card_tools(id, i == 0, i + 1 == visible.len(), p)),
            );
        }
        line = line.child(cell);
    }
    grid.child(line)
}

/// The bar above the sections while the layout is being edited, as `.layout-bar`.
fn layout_bar(s: &AppState, p: Palette) -> El {
    let mut bar = row()
        .key("layout-bar")
        .w_full()
        .min_h(42.0)
        .pl(12.0)
        .pr(8.0)
        .py(7.0)
        .gap(10.0)
        .center_y()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .child(
            text("Move sections with the arrows · hide the ones you don't need")
                .font(fs(12.5))
                .color(p.text_muted),
        );
    let hidden: Vec<&'static str> = card_order(s).into_iter().filter(|id| is_hidden(s, id)).collect();
    if !hidden.is_empty() {
        let mut chips = row().gap(6.0).center_y().child(text("Hidden:").font(fs(12.0)).color(p.text_faint));
        for id in hidden {
            chips = chips.child(
                row()
                    .key(format!("reveal-{id}"))
                    .role("button")
                    .label(format!("Show {} again", card_title(id)))
                    .focusable(true)
                    .h(24.0)
                    .pl(6.0)
                    .pr(9.0)
                    .gap(4.0)
                    .center_y()
                    .radius(12.0)
                    .border(1.0, p.border_strong)
                    .border_dash(3.0, 2.0)
                    .hover(p.hover)
                    .on_press(move |s: &mut AppState| reveal_card(s, id))
                    .child(icons::plus(13.0, p.text_muted))
                    .child(text(card_title(id)).font(fs(12.0)).color(p.text)),
            );
        }
        bar = bar.child(chips);
    }
    let reset = row()
        .key("layout-reset")
        .role("button")
        .label("Reset")
        .focusable(true)
        .h(26.0)
        .px(9.0)
        .center_y()
        .radius(6.0)
        .hover(p.hover)
        .on_press(reset_layout)
        .child(text("Reset").font(fs_medium(12.0)).color(p.text));
    let done = row()
        .key("layout-done")
        .role("button")
        .label("Done")
        .focusable(true)
        .h(26.0)
        .px(9.0)
        .center_y()
        .radius(6.0)
        .fill(p.accent)
        .hover(p.accent_hover)
        .on_press(|s: &mut AppState| s.layout_editing = false)
        .child(text("Done").font(fs_bold(12.0)).color(p.accent_fg));
    bar.child(el().grow(1.0)).child(reset).child(done)
}
