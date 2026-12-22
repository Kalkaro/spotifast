//! The now-playing bar along the bottom of the window.

use egui::emath::GuiRounding as _;
use egui::{Align, Color32, Frame, Layout, Margin, Rect, Sense, UiBuilder, Vec2, pos2, vec2};

use crate::app::{App, NowPlaying};
use crate::i18n::gettext;
use crate::model::{Action, Dialog, DragTrack, Page};
use crate::player::RepeatMode;
use crate::theme::{self, Icon};
use crate::util;

use super::widgets::{PlaylistChecks, SliderEvent, thin_slider, thin_slider_at};

/// How much of the playing art's tint the bar's fill carries.
const TINT_STRENGTH: f32 = 0.12;
/// How long the bar takes to cross over to a new song's tint.
const TINT_FADE_SECONDS: f32 = 0.45;
const TINT_SESSION_ID: &str = "player-bar-tint-session";
/// The playlist checklist a liked song's heart opens.
const LIKED_POPUP_ID: &str = "player-bar-liked-playlists";
/// How strongly the visualizer shows through behind the controls: the
/// spectrum's bars fade from their foot to their top, with a glow around
/// them, a brighter cap above, and a pulse along the foot with the bass.
const SPECTRUM_ALPHA: (f32, f32) = (0.28, 0.08);
const GLOW_ALPHA: f32 = 0.12;
const PEAK_ALPHA: f32 = 0.7;
const PULSE_ALPHA: f32 = 0.35;
/// The peak cap's thickness, and its gap above the band.
const PEAK_HEIGHT: f32 = 2.0;
const PEAK_GAP: f32 = 2.0;
/// The waveform's line, as layers from the widest glow to the core, the
/// shading under it, and its mirrored echo.
const WAVE_LAYERS: [(f32, f32); 3] = [(9.0, 0.06), (4.0, 0.16), (1.6, 0.85)];
const WAVE_FILL_ALPHA: f32 = 0.14;
const WAVE_ECHO_ALPHA: f32 = 0.18;
/// How much more strongly the visualizer paints over a light bar.
const LIGHT_STRENGTH: f32 = 1.5;
/// The gap between spectrum bars.
const SPECTRUM_GAP: f32 = 2.0;

/// Forget this bar's animation session while the sign-in screen is shown.
pub(crate) fn end_tint_session(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<u64>(egui::Id::unique(TINT_SESSION_ID)));
}

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let fill = eased_fill(ui.ctx(), palette.panel, app.now_playing_tint());
    egui::Panel::bottom("player-bar")
        .exact_size(theme::PLAYER_BAR_HEIGHT)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            Frame::new()
                .fill(fill)
                .inner_margin(Margin::symmetric(16, 0)),
        )
        .show(ui, |ui| {
            let rect = ui.max_rect();
            let now = app.now_playing();
            // The whole bar, margins included, behind everything else.
            let behind = rect.expand2(vec2(16.0, 0.0));
            if visualizer(app, ui, behind, now.as_ref()) {
                theme::visualiser_frame(ui.ctx(), app.visualiser_fps());
            }
            // Its empty space is the visualizer's control, as Winamp's
            // visualizer was: a click moves to the next mode. The controls
            // drawn after it take their own clicks.
            if app.settings.player_bar_vis_click
                && (app.visualizers_available()
                    || app.settings.player_bar_vis != crate::settings::PlayerBarVis::Off)
            {
                let empty = ui.interact(
                    behind,
                    ui.scope_id().with("player-bar-visualizer"),
                    Sense::click(),
                );
                // An open tooltip stays while the pointer is inside its widget's
                // rect, and this one spans the bar: offer it only while the empty
                // space itself is hovered, not the controls over it.
                theme::keep_arrow_cursor(&empty);
                let empty = if empty.hovered() {
                    let hint = gettext(app.locale, "Click to change the visualizer");
                    let tip = if app.settings.player_bar_vis == crate::settings::PlayerBarVis::Off {
                        hint.into_owned()
                    } else {
                        format!("{} · {hint}", app.settings.player_bar_vis.label())
                    };
                    empty.on_hover_text_at_pointer(tip)
                } else {
                    empty
                };
                if empty.clicked() {
                    app.actions.push(Action::CyclePlayerBarVis);
                }
            }
            ui.painter().hline(
                rect.x_range(),
                rect.top() + 0.5,
                egui::Stroke::new(1.0, palette.outline),
            );
            let width = rect.width();
            let side = (width * 0.3).clamp(200.0, 420.0);
            let cy = rect.center().y;
            let left = Rect::from_min_max(rect.min, pos2(rect.left() + side, rect.bottom()));
            let center = Rect::from_min_max(
                pos2(rect.left() + side, rect.top()),
                pos2(rect.right() - side, rect.bottom()),
            );

            // egui's cross-axis centring is unreliable across nested layouts of
            // mixed heights, so each region is placed in an explicit band that
            // is sized to its content and centred on the bar's midline.
            let shown = now.clone().or_else(|| app.last_now_playing.clone());
            now_playing_block(app, ui, left, shown.as_ref());

            transport(app, ui, shown.as_ref(), center);

            let right_band =
                Rect::from_min_size(pos2(rect.right() - side, cy - 15.0), vec2(side, 30.0));
            let mut right_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(right_band)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            let transport_right = center.center().x + transport_width() / 2.0;
            extras(app, &mut right_ui, now.as_ref(), transport_right);
        });
}

/// Draws the chosen spectrum or waveform of the song playing on this
/// computer across `rect`, in colours drawn from the cover. It reads the
/// same post-equalizer, pre-volume sound as the mini player's visualizer,
/// so the volume never moves it. Returns whether it is still moving.
fn visualizer(app: &mut App, ui: &egui::Ui, rect: Rect, now: Option<&NowPlaying>) -> bool {
    use crate::settings::PlayerBarVis;
    use crate::vis;
    let mode = app.settings.player_bar_vis;
    let sounding = app.visualizer_sounding(now);
    let dark = ui.visuals().dark_mode;
    let colours = vis_colours(
        app.now_playing_palette(),
        app.palette.accent,
        app.palette.text,
        dark,
    );
    // Keep the visualizer subtle behind the controls on dark themes, and a
    // little stronger over light bars so white doesn't wash it out.
    let strength = if dark { 0.68 } else { LIGHT_STRENGTH * 0.72 };
    let painter = ui.painter().with_clip_rect(rect);
    match mode {
        PlayerBarVis::Off => false,
        PlayerBarVis::Spectrum | PlayerBarVis::Matrix | PlayerBarVis::Prism => {
            if !sounding && app.player_bar_analyser.settled() {
                return false;
            }
            let samples = if sounding {
                app.winamp
                    .tap
                    .window(vis::WIDE_SAMPLES, app.visualizer_lag())
            } else {
                Vec::new()
            };
            let levels = app
                .player_bar_analyser
                .step(&samples, std::time::Instant::now());
            let peaks = app.player_bar_analyser.peaks();
            match mode {
                PlayerBarVis::Spectrum => {
                    spectrum(&painter, rect, &levels, &peaks, &colours, strength);
                }
                PlayerBarVis::Matrix => {
                    matrix(&painter, rect, &levels, &peaks, &colours, strength);
                }
                PlayerBarVis::Prism => {
                    let time = ui.input(|i| i.time) as f32;
                    prism(&painter, rect, &levels, &peaks, &colours, strength, time);
                }
                _ => {}
            }
            sounding || !app.player_bar_analyser.settled()
        }
        PlayerBarVis::Waveform => {
            if !sounding {
                return false;
            }
            // Winamp's scope with a column every eight points or so.
            let count = (rect.width() / 8.0).clamp(75.0, 320.0) as usize;
            let samples = app
                .winamp
                .tap
                .window(count * vis::SCOPE_STEP, app.visualizer_lag());
            waveform(
                &painter,
                rect,
                &vis::scope_line(&samples, count),
                &colours,
                strength,
            );
            true
        }
    }
}

/// The visualizer's colours, swept across from the bass to the treble. With
/// colour from album art they are the cover's own: its hues in the cover's
/// order, then its grey, drawn as a plain grey even when it is a near-black
/// with a cast, so the bass and its pulse carry a hue whenever the cover has
/// one. Otherwise they are the theme's accent for the bass, and the same
/// turned a sixth of the way round the colour wheel for the treble. Each hue
/// is made vivid, then all are kept to a band of
/// brightness, so the words the bars pass behind always stand out: no lighter
/// than [`DARK_CEILING`] under the dark theme's white text, no darker than
/// [`LIGHT_FLOOR`] under the light theme's dark text.
fn vis_colours(
    art: Option<&[[u8; 3]]>,
    accent: Color32,
    icon: Color32,
    dark: bool,
) -> Vec<Color32> {
    use crate::images::has_hue;
    use egui::ecolor::Hsva;
    let keep = |mut colour: Hsva, vivid: bool| {
        colour.s = if vivid { colour.s.max(0.55) } else { 0.0 };
        colour.v = 1.0;
        colour.a = 1.0;
        within_brightness(Color32::from(colour), dark)
    };
    if let Some(art) = art.filter(|art| !art.is_empty()) {
        let colours = |vivid: bool| {
            art.iter()
                .filter(move |&&rgb| has_hue(rgb) == vivid)
                .map(move |&rgb| keep(Hsva::from_srgb(rgb), vivid))
        };
        return colours(true).chain(colours(false)).collect();
    }
    vec![
        within_brightness(accent, dark),
        within_brightness(icon, dark),
    ]
}

/// The colour `at` the given fraction of the way along `colours`, from the
/// first at 0 to the last at 1.
fn swept(colours: &[Color32], at: f32) -> Color32 {
    let Some(last) = colours.len().checked_sub(1) else {
        return Color32::TRANSPARENT;
    };
    if last == 0 {
        return colours[0];
    }
    let place = at.clamp(0.0, 1.0) * last as f32;
    let index = (place as usize).min(last - 1);
    colours[index].lerp_to_gamma(colours[index + 1], place - index as f32)
}

/// The most luminance a visualizer colour has under the dark theme, and the
/// band it is kept in under the light theme, as relative luminance from 0
/// to 1. On white the colour must be dark enough to show at all yet light
/// enough that dark words stay clear over it.
const DARK_CEILING: f32 = 0.35;
const LIGHT_FLOOR: f32 = 0.2;
const LIGHT_CEILING: f32 = 0.4;

/// `colour` with its hue kept and its brightness moved into the band the
/// theme's text reads against: darkened towards black when too light,
/// lightened towards white when too dark.
fn within_brightness(colour: Color32, dark: bool) -> Color32 {
    let linear = egui::Rgba::from(colour);
    let luminance = 0.2126 * linear.r() + 0.7152 * linear.g() + 0.0722 * linear.b();
    let ceiling = if dark { DARK_CEILING } else { LIGHT_CEILING };
    let adjusted = if luminance > ceiling {
        linear * (ceiling / luminance)
    } else if !dark && luminance < LIGHT_FLOOR {
        let toward_white = (LIGHT_FLOOR - luminance) / (1.0 - luminance).max(f32::EPSILON);
        egui::Rgba::from_rgb(
            linear.r() + (1.0 - linear.r()) * toward_white,
            linear.g() + (1.0 - linear.g()) * toward_white,
            linear.b() + (1.0 - linear.b()) * toward_white,
        )
    } else {
        linear
    };
    Color32::from(egui::Rgba::from_rgb(
        adjusted.r(),
        adjusted.g(),
        adjusted.b(),
    ))
}

/// Adds a rectangle shaded from `top` to `bottom`.
fn shaded(mesh: &mut egui::Mesh, rect: Rect, top: Color32, bottom: Color32) {
    let base = mesh.vertices.len() as u32;
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
}

/// Bars rising from the foot of the player bar, swept across the
/// visualizer's colours from the bass to the treble, with a soft glow, a
/// peak cap hanging above each, and the whole foot of the bar breathing with
/// the bass.
fn spectrum(
    painter: &egui::Painter,
    rect: Rect,
    levels: &[f32],
    peaks: &[f32],
    colours: &[Color32],
    strength: f32,
) {
    let bands = levels.len() as f32;
    let width = (rect.width() - SPECTRUM_GAP * (bands - 1.0)) / bands;
    // A full band reaches the top, with room above for its cap.
    let reach = rect.height() - PEAK_GAP - PEAK_HEIGHT - 1.0;
    let mut mesh = egui::Mesh::default();

    // The bass pulse: a glow along the foot, as strong as the low bands.
    let bass = levels.iter().take(levels.len() / 8).copied().sum::<f32>()
        / (levels.len() / 8).max(1) as f32;
    let pulse = Rect::from_min_max(pos2(rect.left(), rect.center().y), rect.right_bottom());
    shaded(
        &mut mesh,
        pulse,
        Color32::TRANSPARENT,
        swept(colours, 0.0).gamma_multiply(PULSE_ALPHA * strength * bass * bass),
    );

    for (index, (level, peak)) in levels.iter().zip(peaks).enumerate() {
        let left = rect.left() + index as f32 * (width + SPECTRUM_GAP);
        let colour = swept(colours, index as f32 / (bands - 1.0));
        let height = level * reach;
        if height >= 1.0 {
            let bar = Rect::from_min_max(
                pos2(left, rect.bottom() - height),
                pos2(left + width, rect.bottom()),
            );
            // The glow: the bar again, wider and fainter.
            shaded(
                &mut mesh,
                bar.expand2(vec2(SPECTRUM_GAP, 3.0)),
                colour.gamma_multiply(GLOW_ALPHA * strength * 0.3),
                colour.gamma_multiply(GLOW_ALPHA * strength),
            );
            let (foot, top) = (SPECTRUM_ALPHA.0 * strength, SPECTRUM_ALPHA.1 * strength);
            shaded(
                &mut mesh,
                bar,
                colour.gamma_multiply(foot + (top - foot) * level),
                colour.gamma_multiply(foot),
            );
        }
        let cap = peak * reach;
        if cap >= 2.0 {
            let y = rect.bottom() - cap - PEAK_GAP;
            let cap_alpha = PEAK_ALPHA * strength.min(1.0);
            shaded(
                &mut mesh,
                Rect::from_min_max(pos2(left, y - PEAK_HEIGHT), pos2(left + width, y)),
                colour.gamma_multiply(cap_alpha),
                colour.gamma_multiply(cap_alpha),
            );
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// The wave as a neon line in layers of glow, swept across the visualizer's
/// colours from the bass to the treble, over a faint shading down to the
/// midline and a dim mirrored echo.
fn waveform(
    painter: &egui::Painter,
    rect: Rect,
    trace: &[f32],
    colours: &[Color32],
    strength: f32,
) {
    if trace.len() < 2 {
        return;
    }
    let reach = rect.height() * 0.46;
    let step = rect.width() / (trace.len() - 1) as f32;
    let midline = rect.center().y;
    let point =
        |index: usize, value: f32| pos2(rect.left() + index as f32 * step, midline - value * reach);
    let colour_at = |index: usize| swept(colours, index as f32 / (trace.len() - 1) as f32);

    // The shading between the wave and the midline.
    let mut mesh = egui::Mesh::default();
    for index in 0..trace.len() - 1 {
        let colour = colour_at(index).gamma_multiply(WAVE_FILL_ALPHA * strength);
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(point(index, trace[index]), colour);
        mesh.colored_vertex(point(index + 1, trace[index + 1]), colour);
        mesh.colored_vertex(pos2(point(index + 1, 0.0).x, midline), Color32::TRANSPARENT);
        mesh.colored_vertex(pos2(point(index, 0.0).x, midline), Color32::TRANSPARENT);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    painter.add(egui::Shape::mesh(mesh));

    // Short runs of line, so the colour can sweep along the wave.
    let run = 8;
    let stroke = |mirror: f32, width: f32, alpha: f32| {
        let mut start = 0;
        while start < trace.len() - 1 {
            let end = (start + run).min(trace.len() - 1);
            let points = (start..=end)
                .map(|index| point(index, trace[index] * mirror))
                .collect();
            let colour = colour_at((start + end) / 2).gamma_multiply(alpha);
            painter.add(egui::Shape::line(points, egui::Stroke::new(width, colour)));
            start = end;
        }
    };
    let stroke_scale = strength.min(1.0);
    stroke(-0.6, 1.0, WAVE_ECHO_ALPHA * stroke_scale);
    for (width, alpha) in WAVE_LAYERS {
        stroke(1.0, width, alpha * stroke_scale);
    }
}

/// Hardware OLED dot-matrix LED equalizer: crisp rounded cells with faint
/// unlit display pockets, soft cell bloom, and luminous floating peak LEDs.
fn matrix(
    painter: &egui::Painter,
    rect: Rect,
    levels: &[f32],
    peaks: &[f32],
    colours: &[Color32],
    strength: f32,
) {
    if levels.is_empty() {
        return;
    }
    const ROWS: usize = 9;
    let cell_gap = 2.5;
    let pad_y = 6.0;
    let avail_h = (rect.height() - pad_y * 2.0).max(16.0);
    let cell_h = ((avail_h - cell_gap * (ROWS - 1) as f32) / ROWS as f32).max(2.0);
    let cell_w = (cell_h * 1.45).clamp(6.0, 14.0);
    let pitch_x = cell_w + cell_gap;
    let cols = ((rect.width() - 12.0) / pitch_x).floor().max(8.0) as usize;
    let total_w = cols as f32 * pitch_x - cell_gap;
    let start_x = rect.center().x - total_w * 0.5;
    let usable_bands = (levels.len() * 4 / 5).max(1);

    let mut bg_mesh = egui::Mesh::default();
    let mut fg_mesh = egui::Mesh::default();

    let add_quad = |mesh: &mut egui::Mesh, r: Rect, col: Color32| {
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(r.left_top(), col);
        mesh.colored_vertex(r.right_top(), col);
        mesh.colored_vertex(r.right_bottom(), col);
        mesh.colored_vertex(r.left_bottom(), col);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    };

    for col in 0..cols {
        let frac = col as f32 / (cols - 1).max(1) as f32;
        let band_f = frac.powf(1.15) * (usable_bands - 1) as f32;
        let b0 = band_f as usize;
        let b1 = (b0 + 1).min(usable_bands - 1);
        let bf = band_f.fract();
        let level = (levels[b0] * (1.0 - bf) + levels[b1] * bf).clamp(0.0, 1.0);
        let peak = (peaks[b0] * (1.0 - bf) + peaks[b1] * bf).clamp(0.0, 1.0);

        let lit_exact = level * ROWS as f32;
        let peak_row = ((peak * ROWS as f32).floor() as usize).min(ROWS - 1);
        let x0 = start_x + col as f32 * pitch_x;
        let col_colour = swept(colours, frac);

        for row in 0..ROWS {
            let y1 = rect.bottom() - pad_y - row as f32 * (cell_h + cell_gap);
            let cell = Rect::from_min_max(pos2(x0, y1 - cell_h), pos2(x0 + cell_w, y1));
            let row_frac = row as f32 / (ROWS - 1).max(1) as f32;

            // Faint etched unlit LED pocket.
            add_quad(&mut bg_mesh, cell, col_colour.gamma_multiply(0.045 * strength));

            let fill = (lit_exact - row as f32).clamp(0.0, 1.0);
            if fill > 0.02 {
                // Soft outer LED halo.
                let halo_a = (0.10 + 0.08 * row_frac) * fill * strength;
                add_quad(
                    &mut fg_mesh,
                    cell.expand(1.5),
                    col_colour.gamma_multiply(halo_a),
                );
                // Crisp LED body, hotter toward the top rows.
                let body_a = (0.28 + 0.34 * row_frac) * fill * strength.min(1.2);
                add_quad(&mut fg_mesh, cell, col_colour.gamma_multiply(body_a));
                // Inner bright filament strip.
                let inner = cell.shrink2(vec2(cell_w * 0.22, cell_h * 0.28));
                add_quad(
                    &mut fg_mesh,
                    inner,
                    col_colour
                        .lerp_to_gamma(Color32::WHITE, 0.35 * row_frac)
                        .gamma_multiply((0.35 + 0.40 * row_frac) * fill * strength.min(1.0)),
                );
            } else if peak > 0.05 && row == peak_row {
                add_quad(
                    &mut fg_mesh,
                    cell.expand(1.2),
                    col_colour.gamma_multiply(0.18 * strength),
                );
                add_quad(
                    &mut fg_mesh,
                    cell,
                    col_colour
                        .lerp_to_gamma(Color32::WHITE, 0.45)
                        .gamma_multiply(0.75 * strength.min(1.0)),
                );
            }
        }
    }
    painter.add(egui::Shape::mesh(bg_mesh));
    painter.add(egui::Shape::mesh(fg_mesh));
}

/// Three-layer crystalline faceted prism terrain with directional shading and
/// razor-sharp luminous glass edges.
fn prism(
    painter: &egui::Painter,
    rect: Rect,
    levels: &[f32],
    peaks: &[f32],
    colours: &[Color32],
    strength: f32,
    time: f32,
) {
    if levels.is_empty() {
        return;
    }
    let usable = (levels.len() * 3 / 4).max(1);
    let draw_layer = |src: &[f32],
                      facets: usize,
                      height_scale: f32,
                      hue_shift: f32,
                      base_alpha: f32,
                      edge_alpha: f32,
                      phase: f32| {
        let mut pts = Vec::with_capacity(facets + 1);
        for i in 0..=facets {
            let t = i as f32 / facets as f32;
            // Subtle breathing drift on horizontal vertex placement (interior only).
            let jitter = if i == 0 || i == facets {
                0.0
            } else {
                ((i as f32 * 2.1 + time * 0.9 + phase).sin()) * (0.22 / facets as f32)
            };
            let x = rect.left() + (t + jitter).clamp(0.0, 1.0) * rect.width();
            // Mirror gently from center so mountains frame the player bar evenly.
            let dist = ((t - 0.5).abs() * 2.0).clamp(0.0, 1.0);
            let b_idx = ((dist.powf(1.2) * (usable - 1) as f32) as usize).min(usable - 1);
            let h = src[b_idx].clamp(0.0, 1.0) * rect.height() * height_scale;
            pts.push(pos2(x, rect.bottom() - h));
        }

        let mut mesh = egui::Mesh::default();
        for i in 0..facets {
            let p0 = pts[i];
            let p1 = pts[i + 1];
            let b0 = pos2(p0.x, rect.bottom());
            let b1 = pos2(p1.x, rect.bottom());
            // Split each column into two diagonally shaded crystal facets!
            let mid = pos2(
                (p0.x + p1.x) * 0.5,
                rect.bottom() - ((rect.bottom() - p0.y).max(rect.bottom() - p1.y)) * 0.45,
            );
            let frac = ((i as f32 / facets as f32) + hue_shift).fract();
            let col = swept(colours, frac);
            // Directional slope lighting: upward-facing left slopes catch more light.
            let slope = (p0.y - p1.y).clamp(-30.0, 30.0) / 30.0;
            let lit = (1.0 + slope * 0.45).clamp(0.55, 1.45);
            let c_top_a = col
                .lerp_to_gamma(Color32::WHITE, (slope.max(0.0)) * 0.25)
                .gamma_multiply(base_alpha * lit * strength);
            let c_top_b = col.gamma_multiply(base_alpha * (1.25 - lit * 0.3) * strength);
            let c_mid = col.gamma_multiply(base_alpha * 0.72 * strength);
            let c_bot = col.gamma_multiply(base_alpha * 0.16 * strength);

            let tri = |mesh: &mut egui::Mesh,
                       a: egui::Pos2,
                       ca: Color32,
                       b: egui::Pos2,
                       cb: Color32,
                       c: egui::Pos2,
                       cc: Color32| {
                let base = mesh.vertices.len() as u32;
                mesh.colored_vertex(a, ca);
                mesh.colored_vertex(b, cb);
                mesh.colored_vertex(c, cc);
                mesh.add_triangle(base, base + 1, base + 2);
            };
            // Left upper facet, right upper facet, lower left & right base facets.
            tri(&mut mesh, p0, c_top_a, p1, c_top_b, mid, c_mid);
            tri(&mut mesh, p0, c_top_a.gamma_multiply(0.75), mid, c_mid, b0, c_bot);
            tri(&mut mesh, mid, c_mid.gamma_multiply(0.85), p1, c_top_b.gamma_multiply(0.75), b1, c_bot);
            tri(&mut mesh, b0, c_bot, mid, c_mid.gamma_multiply(0.6), b1, c_bot);

            // Diagonal facet seam shimmer.
            let edge_scale = strength.min(1.0);
            if (rect.bottom() - p0.y).max(rect.bottom() - p1.y) > 8.0 {
                painter.line_segment(
                    [p0, mid],
                    egui::Stroke::new(0.8, col.gamma_multiply(edge_alpha * 0.45 * edge_scale)),
                );
                painter.line_segment(
                    [p1, mid],
                    egui::Stroke::new(0.8, col.gamma_multiply(edge_alpha * 0.35 * edge_scale)),
                );
            }
        }
        painter.add(egui::Shape::mesh(mesh));

        // Crystalline ridge highlight.
        let edge_scale = strength.min(1.0);
        for i in 0..facets {
            let frac = ((i as f32 / facets as f32) + hue_shift).fract();
            let col = swept(colours, frac);
            painter.line_segment(
                [pts[i], pts[i + 1]],
                egui::Stroke::new(
                    3.2,
                    col.gamma_multiply(edge_alpha * 0.28 * strength),
                ),
            );
            painter.line_segment(
                [pts[i], pts[i + 1]],
                egui::Stroke::new(
                    1.2,
                    col.lerp_to_gamma(Color32::WHITE, 0.3)
                        .gamma_multiply(edge_alpha * edge_scale),
                ),
            );
        }
    };

    // Back peak silhouette -> mid harmonic crystal -> front bright shards.
    draw_layer(peaks, 16, 0.90, 0.35, 0.14, 0.30, 0.0);
    draw_layer(levels, 22, 0.78, 0.15, 0.22, 0.48, 2.1);
    draw_layer(levels, 30, 0.62, 0.0, 0.28, 0.72, 4.3);
}

/// Ease the final fill's RGB. Untinted custom panels keep their alpha while
/// the colour returns to the panel colour.
fn eased_fill(ctx: &egui::Context, panel: Color32, tint: Option<Color32>) -> Color32 {
    let target = tint.map_or(panel, |tint| {
        super::blend_background(panel, tint, TINT_STRENGTH)
    });
    // Color32 stores premultiplied RGB, so interpolate unmultiplied channels.
    let [r, g, b, _] = target.to_srgba_unmultiplied();
    // A new pass after sign-out gets new ids without clearing other animations.
    let pass = ctx.cumulative_pass_nr();
    let session = ctx.data_mut(|data| {
        *data.get_temp_mut_or_insert_with(egui::Id::unique(TINT_SESSION_ID), || pass)
    });
    let channel = |axis: &'static str, value: u8| {
        ctx.animate_value_with_time(
            egui::Id::unique(("player-bar-tint", session, axis)),
            f32::from(value),
            crate::motion::seconds(ctx, TINT_FADE_SECONDS),
        )
        .round() as u8
    };
    let eased = [channel("r", r), channel("g", g), channel("b", b)];
    if eased == [r, g, b] {
        target
    } else {
        Color32::from_rgba_unmultiplied(eased[0], eased[1], eased[2], target.a())
    }
}

fn now_playing_block(app: &mut App, ui: &mut egui::Ui, region: Rect, now: Option<&NowPlaying>) {
    let palette = app.palette;
    let cy = region.center().y;
    let cover_rect = Rect::from_min_size(pos2(region.left() + 4.0, cy - 28.0), Vec2::splat(56.0));

    let Some(now) = now else {
        super::widgets::paint_cover(ui, &palette, None, cover_rect, 6.0, Icon::Music, None);
        let text_left = cover_rect.right() + 12.0;
        let text_rect = Rect::from_min_size(
            pos2(text_left, cy - 17.0),
            vec2((region.right() - text_left - 8.0).max(40.0), 34.0),
        );
        let mut text_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(text_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        text_ui.spacing_mut().item_spacing.y = 2.0;
        theme::text(
            &mut text_ui,
            gettext(app.locale, "Nothing playing"),
            theme::medium(14.0),
            palette.secondary,
        );
        theme::text(
            &mut text_ui,
            gettext(app.locale, "Pick a song, album, or playlist"),
            theme::regular(12.0),
            palette.dim,
        );
        return;
    };

    super::widgets::playing_cover(
        ui,
        &palette,
        app.backend.art(),
        "player-bar",
        app.small_art(now, cover_rect.width()),
        cover_rect,
        6.0,
    );
    let song = app.now_playing_item();
    let drag_sense = if song.is_some() {
        Sense::click_and_drag()
    } else {
        Sense::click()
    };
    let cover_response = ui
        .interact(
            cover_rect,
            egui::Id::unique("now-playing-cover"),
            drag_sense,
        )
        .on_hover_cursor(if song.is_some() {
            egui::CursorIcon::Grab
        } else {
            egui::CursorIcon::Default
        });
    // Hovering the cover offers to dock the art large at the sidebar's
    // bottom, the way Spotify expands it. (#92)
    let art_available = now.art_url.is_some() || now.art_small.is_some();
    let expand_rect = Rect::from_center_size(
        pos2(cover_rect.right() - 10.0, cover_rect.top() + 10.0),
        Vec2::splat(18.0),
    );
    let offer_expand = art_available && !app.settings.art_expanded && app.settings.sidebar_visible;
    let over_expand = offer_expand && ui.rect_contains_pointer(expand_rect);
    if cover_response.clicked() && !over_expand {
        // The cover opens enlarged in the middle of the window over a dimmed
        // backdrop, as a page's header cover does. The title opens the album.
        if let Some(url) = now.art_url.as_ref().or(now.art_small.as_ref()) {
            app.actions.push(Action::ShowDialog(Dialog::CoverArt {
                url: url.clone(),
                shown: now.art_small.clone(),
                title: now.title.clone(),
            }));
        } else if let Some(id) = &now.album_id {
            app.actions.push(Action::Open(Page::Album(id.clone())));
        } else if let Some(id) = &now.show_id {
            app.actions.push(Action::Open(Page::Show(id.clone())));
        }
    }
    if offer_expand && (cover_response.hovered() || over_expand) {
        let expand = ui.interact(
            expand_rect,
            egui::Id::unique("now-playing-art-expand"),
            Sense::click(),
        );
        ui.painter()
            .circle_filled(expand_rect.center(), 9.0, palette.panel.gamma_multiply(0.9));
        Icon::ChevronUp.image(palette.text, 12.0).paint_at(
            ui,
            Rect::from_center_size(expand_rect.center(), Vec2::splat(12.0)),
        );
        if expand.clicked() {
            app.settings.art_expanded = true;
            app.actions.push(Action::SettingsChanged);
        }
    }
    let unblur_status = if now.is_episode {
        crate::unblur::UnblurStatus::None
    } else {
        app.unblur.status(&now.uri)
    };
    let show_unblur = !matches!(unblur_status, crate::unblur::UnblurStatus::None);
    let unblur_reserve = if show_unblur { 21.0 } else { 0.0 };
    let heart_width = if now.is_episode { 0.0 } else { 42.0 };
    let text_left = cover_rect.right() + 12.0;
    let text_width = (region.right() - text_left - heart_width).max(40.0);
    let title_max_width = (text_width - unblur_reserve).max(40.0);
    let (title_h, subtitle_h, title_display_w, displayed_text_width) = {
        let title =
            ui.painter()
                .layout_no_wrap(now.title.clone(), theme::medium(14.0), palette.text);
        let subtitle = ui.painter().layout_no_wrap(
            now.subtitle.clone(),
            theme::regular(12.0),
            palette.secondary,
        );
        let title_display_w = title.size().x.min(title_max_width);
        let title_row_w = title_display_w + unblur_reserve;
        (
            title.size().y,
            subtitle.size().y,
            title_display_w,
            title_row_w.max(subtitle.size().x).min(text_width),
        )
    };
    let info_rect = Rect::from_min_size(pos2(text_left, cy - 18.0), vec2(text_width, 36.0));
    let flip_painter = ui
        .painter()
        .with_clip_rect(info_rect.expand2(vec2(6.0, 12.0)).intersect(ui.clip_rect()));

    let mut text_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(info_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    text_ui.set_clip_rect(info_rect.intersect(ui.clip_rect()));
    text_ui.spacing_mut().item_spacing.y = 2.0;
    let title_rect = Rect::from_min_size(info_rect.min, vec2(title_max_width, title_h));
    let title_animating = super::flip_text::show_flip_line(
        &flip_painter,
        ui.ctx(),
        egui::Id::unique("player-bar-title-flip"),
        title_rect,
        Align::Min,
        &now.title,
        theme::medium(14.0),
        palette.text,
        0.0,
        ui.opacity(),
    );
    let title_response = if title_animating {
        text_ui
            .allocate_rect(title_rect, drag_sense)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    } else if show_unblur {
        text_ui
            .allocate_ui_with_layout(
                vec2(title_max_width, title_h),
                Layout::left_to_right(Align::Center),
                |ui| {
                    theme::link(ui, &now.title, theme::medium(14.0), palette.text)
                        .interact(drag_sense)
                },
            )
            .inner
    } else {
        theme::link(&mut text_ui, &now.title, theme::medium(14.0), palette.text)
            .interact(drag_sense)
    };
    if title_response.clicked() {
        if let Some(id) = &now.album_id {
            app.actions.push(Action::Open(Page::Album(id.clone())));
        } else if let Some(id) = &now.show_id {
            app.actions.push(Action::Open(Page::Show(id.clone())));
        }
    }
    let mut responses = vec![cover_response, title_response];
    let subtitle_rect = Rect::from_min_size(
        pos2(info_rect.left(), title_rect.bottom() + 2.0),
        vec2(text_width, subtitle_h),
    );
    let subtitle_animating = super::flip_text::show_flip_line(
        &flip_painter,
        ui.ctx(),
        egui::Id::unique("player-bar-subtitle-flip"),
        subtitle_rect,
        Align::Min,
        &now.subtitle,
        theme::regular(12.0),
        palette.secondary,
        super::flip_text::SUBTITLE_STAGGER,
        ui.opacity(),
    );
    if subtitle_animating {
        let response = text_ui.allocate_rect(subtitle_rect, drag_sense);
        responses.push(response);
    } else {
        text_ui.horizontal_top(|ui| {
            if now.artists.is_empty() {
                let response =
                    theme::link(ui, &now.subtitle, theme::regular(12.0), palette.secondary)
                        .interact(drag_sense);
                if response.clicked()
                    && let Some(id) = &now.show_id
                {
                    app.actions.push(Action::Open(Page::Show(id.clone())));
                }
                responses.push(response);
            } else {
                ui.spacing_mut().item_spacing.x = 0.0;
                for (index, artist) in now.artists.iter().enumerate() {
                    if index > 0 {
                        theme::text(ui, ", ", theme::regular(12.0), palette.secondary);
                    }
                    let response = if artist.id.is_some() {
                        theme::link(ui, &artist.name, theme::regular(12.0), palette.secondary)
                    } else {
                        theme::text(ui, &artist.name, theme::regular(12.0), palette.secondary)
                    }
                    .interact(drag_sense);
                    if response.clicked()
                        && let Some(id) = &artist.id
                    {
                        app.actions.push(Action::Open(Page::Artist(id.clone())));
                    }
                    responses.push(response);
                }
            }
        });
    }
    if responses
        .iter()
        .any(|response| response.drag_started_by(egui::PointerButton::Primary))
        && let Some(item) = &song
    {
        egui::DragAndDrop::set_payload(
            ui.ctx(),
            DragTrack {
                title: item.name().to_string(),
                image: app.item_image(item, 64),
                items: vec![item.clone()],
                from: None,
                source_playlist: None,
            },
        );
    }

    if show_unblur {
        let badge_rect = Rect::from_min_size(
            pos2(text_left + title_display_w + 6.0, title_rect.center().y - 7.5),
            Vec2::splat(15.0),
        );
        let (fetching, tooltip) = match &unblur_status {
            crate::unblur::UnblurStatus::Fetching => {
                (true, "Fetching unblurred audio…".to_string())
            }
            crate::unblur::UnblurStatus::Ready { cached, .. } => {
                if *cached {
                    (false, "Unblurred".to_string())
                } else {
                    (true, "Fetching unblurred audio…".to_string())
                }
            }
            crate::unblur::UnblurStatus::None => (false, String::new()),
        };
        super::widgets::paint_unblur_badge(ui.painter(), badge_rect, &palette, fetching);
        let badge_response = ui
            .interact(
                badge_rect,
                egui::Id::unique("now-playing-unblur-badge"),
                Sense::click(),
            )
            .on_hover_text(tooltip);
        responses.push(badge_response);
    }

    // The playing thing answers the same right-click menu as a table row,
    // from the cover or the words.
    if let Some(item) = &song {
        let context = app.editable_context_playlist();
        for response in &responses {
            fastframe_ui::Menu::new().show_context(response, |ui| {
                super::widgets::item_menu(ui, app, item, context.as_ref(), None)
            });
        }
    }

    if !now.is_episode {
        let saved = app.is_saved(&now.uri).unwrap_or(false);
        // A liked heart stays green under the pointer, like shuffle.
        let (icon, color, hover, tooltip) = if saved {
            (
                Icon::HeartFilled,
                palette.accent,
                palette.accent_hover,
                gettext(app.locale, "Add to playlist"),
            )
        } else {
            (
                Icon::Heart,
                palette.secondary,
                palette.text,
                gettext(app.locale, "Save to Liked Songs"),
            )
        };
        // Sit the heart just past the actual text, not at the region's far
        // edge, so it stays visually attached to the title.
        let heart_x = (text_left + displayed_text_width + 21.0).min(region.right() - 21.0);
        let heart_rect = Rect::from_center_size(pos2(heart_x, cy), Vec2::splat(30.0));
        let mut heart_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(heart_rect)
                .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
        );
        let response = theme::icon_button(&mut heart_ui, icon, 17.0, color, hover, &tooltip);
        let popup_id = egui::Id::unique(LIKED_POPUP_ID);
        let query_id = popup_id.with("query");
        let checks_id = popup_id.with("checks");
        // What the menu holds while open, dropped once it closes.
        let forget = |ui: &mut egui::Ui| {
            ui.data_mut(|data| {
                data.remove::<String>(query_id);
                data.remove::<PlaylistChecks>(checks_id);
            });
        };
        // A liked song's heart opens a checklist of Liked Songs and the
        // playlists, as Spotify's phone app does: checks change nothing
        // until Done, and a click outside drops them. The first click on a
        // song not yet liked still likes it at once (#792).
        match song.as_ref().filter(|_| saved) {
            None => {
                egui::Popup::close_id(ui.ctx(), popup_id);
                forget(ui);
                if response.clicked() {
                    app.actions.push(Action::ToggleSaved(now.uri.clone()));
                }
            }
            Some(item) => {
                let shown = fastframe_ui::Menu::new()
                    .id(popup_id)
                    .close_on_click_outside(true)
                    .show(&response, |menu| {
                        let ui = menu.ui();
                        let stored = ui.data(|data| data.get_temp::<String>(query_id));
                        let fresh = stored.is_none();
                        let mut query = stored.unwrap_or_default();
                        let mut checks = ui
                            .data(|data| data.get_temp::<PlaylistChecks>(checks_id))
                            .filter(|checks| checks.uri == item.uri())
                            .unwrap_or_else(|| PlaylistChecks::new(app, item));
                        let before = app.actions.len();
                        let field = super::widgets::playlist_picker(
                            ui,
                            app,
                            std::slice::from_ref(item),
                            &mut query,
                            Some(&mut checks),
                        );
                        if fresh {
                            field.request_focus();
                        }
                        super::widgets::picker_separator(ui, &palette);
                        let done = ui
                            .with_layout(Layout::right_to_left(Align::Center), |ui| {
                                theme::pill_button(ui, &palette, &gettext(app.locale, "Done"), true)
                            })
                            .inner
                            .clicked();
                        if done {
                            if !checks.liked {
                                app.actions.push(Action::ToggleSaved(now.uri.clone()));
                            }
                            let changes = checks.changes(app, item);
                            app.actions.extend(changes);
                        }
                        ui.data_mut(|data| {
                            data.insert_temp(query_id, query);
                            data.insert_temp(checks_id, checks);
                        });
                        // Done or New playlist closes it.
                        if done || app.actions.len() > before {
                            menu.close();
                        }
                    });
                if shown.is_none() {
                    forget(ui);
                }
            }
        }
    }
}

/// The transport's button widths: icon buttons occupy icon size + 12; the
/// disc is 36.
const TRANSPORT_WIDTHS: [f32; 5] = [29.0, 30.0, 36.0, 30.0, 29.0];
const TRANSPORT_GAP: f32 = 10.0;

/// The transport's buttons from Shuffle to Repeat, centred in the bar.
fn transport_width() -> f32 {
    TRANSPORT_WIDTHS.iter().sum::<f32>() + TRANSPORT_GAP * 4.0
}

/// The id of the transport's `name` button, drawn in its cell without the
/// child Ui it once had: the id the child took from `ui` stays taken, so
/// the bar's later widgets keep theirs.
fn transport_id(ui: &mut egui::Ui, name: &'static str) -> egui::Id {
    ui.skip_ahead_auto_ids(1);
    ui.scope_id().with(("transport", name))
}

fn transport(app: &mut App, ui: &mut egui::Ui, now: Option<&NowPlaying>, region: Rect) {
    let palette = app.palette;
    // Everything here is placed with explicit rects: egui's implicit rows
    // centre each widget in the row height known when it is added, which
    // left earlier icons riding high next to the play disc.
    //
    // The buttons row (36) and the progress row (~15, after a 6px gap) form
    // one cluster, centred as a group in the 88px bar: the buttons sit 8px
    // above the bar's midline and the progress row 23px below it. Measured
    // on screen this puts equal breathing room above and beneath the
    // cluster.
    let cy = region.center().y - 8.0;
    let enabled = now.is_some_and(|now| now.can_control) || app.is_connected();
    let playing = now.is_some_and(|now| now.playing);
    let loading = now.is_some_and(|now| now.loading);
    let shuffle = now.map_or_else(|| app.playing_context_shuffle(), |now| now.shuffle);
    let repeat = now.map(|now| now.repeat).unwrap_or_default();
    let dim = if enabled {
        palette.secondary
    } else {
        palette.dim
    };

    let widths = TRANSPORT_WIDTHS;
    let mut x = region.center().x - transport_width() / 2.0;
    let mut slot = |width: f32| {
        let rect = Rect::from_center_size(pos2(x + width / 2.0, cy), vec2(width, 36.0));
        x += width + TRANSPORT_GAP;
        rect
    };
    let centered = |ui: &mut egui::Ui, rect: Rect| {
        ui.new_child(
            UiBuilder::new()
                .max_rect(rect)
                .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
        )
    };
    let hidden = ui.opacity() == 0.0;

    let shuffle_color = if shuffle { palette.accent } else { dim };
    let id = transport_id(ui, "shuffle");
    let shuffle_button = theme::icon_button_in_cell(
        ui,
        id,
        slot(widths[0]),
        Icon::Shuffle,
        17.0,
        shuffle_color,
        if shuffle {
            palette.accent_hover
        } else {
            palette.text
        },
        hidden,
        &gettext(app.locale, "Shuffle"),
    );
    shuffle_button.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::CheckBox,
            ui.is_enabled(),
            shuffle,
            gettext(app.locale, "Shuffle"),
        )
    });
    if shuffle_button.clicked() {
        app.actions.push(Action::ToggleShuffle);
    }

    let id = transport_id(ui, "previous");
    if theme::icon_button_in_cell(
        ui,
        id,
        slot(widths[1]),
        Icon::SkipBackFilled,
        18.0,
        dim,
        palette.text,
        hidden,
        &gettext(app.locale, "Previous"),
    )
    .clicked()
    {
        app.actions.push(Action::Previous);
    }

    let disc = slot(widths[2]);
    if loading || app.any_play_pending() {
        let mut cell = centered(ui, disc);
        theme::circle_spinner(
            &mut cell,
            36.0,
            palette.text,
            palette.window,
            &gettext(app.locale, "Loading…"),
        );
    } else {
        let icon = if playing {
            Icon::PauseFilled
        } else {
            Icon::PlayFilled
        };
        let hover = palette.text_hover();
        let id = transport_id(ui, "play");
        if theme::circle_button_in_cell(
            ui,
            id,
            disc,
            icon,
            36.0,
            palette.text,
            hover,
            palette.window,
            &if playing {
                gettext(app.locale, "Pause")
            } else {
                gettext(app.locale, "Play")
            },
        )
        .clicked()
        {
            app.actions.push(Action::TogglePlay);
        }
    }

    let id = transport_id(ui, "next");
    if theme::icon_button_in_cell(
        ui,
        id,
        slot(widths[3]),
        Icon::SkipForwardFilled,
        18.0,
        dim,
        palette.text,
        hidden,
        &gettext(app.locale, "Next"),
    )
    .clicked()
    {
        app.actions.push(Action::Next);
    }

    let (repeat_icon, repeat_color, tooltip) = match repeat {
        RepeatMode::Off => (Icon::Repeat, dim, gettext(app.locale, "Repeat")),
        RepeatMode::Context => (
            Icon::Repeat,
            palette.accent,
            gettext(app.locale, "Repeat one"),
        ),
        RepeatMode::Track => (
            Icon::Repeat1,
            palette.accent,
            gettext(app.locale, "Repeat off"),
        ),
    };
    let id = transport_id(ui, "repeat");
    if theme::icon_button_in_cell(
        ui,
        id,
        slot(widths[4]),
        repeat_icon,
        17.0,
        repeat_color,
        if repeat == RepeatMode::Off {
            palette.text
        } else {
            palette.accent_hover
        },
        hidden,
        &tooltip,
    )
    .clicked()
    {
        app.actions.push(Action::CycleRepeat);
    }

    // Progress row, just below the buttons (disc bottom + 6px gap + half of
    // the time text's line height).
    let row_cy = cy + 31.0;
    let slider_width = (region.width() - 120.0).clamp(120.0, 620.0);
    let (position, duration) = now
        .map(|now| (now.position_ms, now.duration_ms))
        .unwrap_or((0, 0));
    let shown_position = match app.seek_preview {
        Some(fraction) => (fraction * duration as f32) as u32,
        None => position,
    };
    let time_color = if now.is_some() {
        palette.secondary
    } else {
        palette.dim
    };
    let slider_left = region.center().x - slider_width / 2.0;
    ui.painter().text(
        pos2(slider_left - 8.0, row_cy),
        egui::Align2::RIGHT_CENTER,
        util::format_duration_ms(shown_position),
        theme::regular(11.5),
        time_color,
    );
    let slider_rect =
        Rect::from_center_size(pos2(region.center().x, row_cy), vec2(slider_width, 16.0));
    // The slider fills its rectangle, as it did in a child Ui of its own;
    // the id that child took stays taken, so the bar's later ids keep.
    ui.skip_ahead_auto_ids(1);
    let fraction = if duration > 0 {
        position as f32 / duration as f32
    } else {
        0.0
    };
    match thin_slider_at(
        ui,
        &palette,
        egui::Id::unique("seek-slider"),
        &gettext(app.locale, "Playback position (%)"),
        fraction,
        slider_rect.round_ui(),
        None,
    ) {
        SliderEvent::Dragging(value) => app.seek_preview = Some(value),
        SliderEvent::Committed(value) => {
            app.seek_preview = None;
            if duration > 0 {
                app.actions
                    .push(Action::Seek((value * duration as f32) as u32));
            }
        }
        SliderEvent::None => {}
    }
    ui.painter().text(
        pos2(slider_left + slider_width + 8.0, row_cy),
        egui::Align2::LEFT_CENTER,
        util::format_duration_ms(duration),
        theme::regular(11.5),
        time_color,
    );
}

/// What the right of the bar always holds, in points: the volume slider and
/// its button, the devices, queue and lyrics buttons, and the gaps.
const EXTRAS_WIDTH: f32 = 92.0 + 4.0 * (18.0 + theme::ICON_BUTTON_PAD) + 4.0 * 6.0 + 4.0;

/// Whether the full screen button has room beside the rest, keeping clear of
/// the transport, with `room` points to the right of it.
fn full_screen_button_fits(room: f32) -> bool {
    room >= EXTRAS_WIDTH + 18.0 + theme::ICON_BUTTON_PAD + 6.0 + TRANSPORT_GAP
}

fn extras(app: &mut App, ui: &mut egui::Ui, now: Option<&NowPlaying>, transport_right: f32) {
    let palette = app.palette;
    ui.spacing_mut().item_spacing.x = 6.0;
    let volume = now
        .map(|now| now.volume_percent)
        .or(app.last_volume_percent)
        .unwrap_or_else(|| crate::app::volume_to_percent(app.local.volume));
    let shown = match app.volume_preview {
        Some(fraction) => (fraction * 100.0).round() as u8,
        None => volume,
    };
    // Some remote devices, such as a phone playing over Bluetooth, refuse
    // volume changes from other apps: show their volume but don't offer to
    // change it.
    let adjustable = !app.soloist_waiting() && now.is_none_or(|now| now.can_set_volume);
    // The bar's last control, right of the volume, like Spotify's. It gives
    // way before anything else, once Listening activity has; **F** stays.
    let room = ui.max_rect().right() - transport_right;
    if full_screen_button_fits(room) {
        let inside = app.lyrics_fullscreen.is_some();
        let (icon, tip) = if inside {
            (Icon::Shrink, gettext(app.locale, "Leave full screen (Esc)"))
        } else {
            (Icon::Expand, gettext(app.locale, "Full screen lyrics"))
        };
        if theme::icon_button(ui, icon, 18.0, palette.secondary, palette.text, &tip).clicked() {
            app.actions.push(Action::SetLyricsFullscreen(!inside));
        }
    }
    let controls = ui.add_enabled_ui(adjustable, |ui| {
        match thin_slider(
            ui,
            &palette,
            egui::Id::unique("volume-slider"),
            &gettext(app.locale, "Volume (%)"),
            shown as f32 / 100.0,
            92.0,
            Some(0.05),
        ) {
            SliderEvent::Dragging(value) => {
                app.volume_preview = Some(value);
                app.actions
                    .push(Action::PreviewVolume((value * 100.0).round() as u8));
            }
            SliderEvent::Committed(value) => {
                app.volume_preview = None;
                app.actions
                    .push(Action::SetVolume((value * 100.0).round() as u8));
            }
            SliderEvent::None => {}
        }
        let volume_icon = match shown {
            0 => Icon::VolumeX,
            1..=33 => Icon::Volume,
            34..=66 => Icon::Volume1,
            _ => Icon::Volume2,
        };
        if theme::icon_button(
            ui,
            volume_icon,
            18.0,
            palette.secondary,
            palette.text,
            &if shown == 0 {
                gettext(app.locale, "Unmute")
            } else {
                gettext(app.locale, "Mute")
            },
        )
        .clicked()
        {
            app.actions.push(Action::ToggleMute);
        }
    });
    if !adjustable {
        ui.interact(
            controls.response.rect,
            egui::Id::unique("volume-fixed"),
            egui::Sense::hover(),
        )
        .on_hover_text(gettext(
            app.locale,
            "This device's volume can't be changed from Spotifast",
        ));
    }
    ui.add_space(4.0);
    if random_dice_button(
        ui,
        &palette,
        app.random_song_pending,
        &gettext(app.locale, "Play a random song"),
    )
    .clicked()
    {
        app.actions.push(Action::PlayRandomSong);
    }
    let queue_open = app.show_queue_panel || matches!(app.page(), Page::Queue);
    let queue_button = theme::icon_button(
        ui,
        Icon::ListVideo,
        18.0,
        if queue_open {
            palette.accent
        } else {
            palette.secondary
        },
        palette.text,
        &gettext(app.locale, "Queue"),
    );
    if queue_button.clicked() {
        app.actions.push(Action::ToggleQueuePanel);
    }
    // A dragged song dropped on the queue button queues it, same as the
    // "Add to queue" menu item.
    if let Some(track) = queue_button.dnd_release_payload::<DragTrack>() {
        app.actions.push(Action::QueueMany {
            songs: track
                .items
                .iter()
                .map(|item| (item.uri().to_string(), item.name().to_string()))
                .collect(),
        });
    }
    if theme::icon_button(
        ui,
        Icon::Mic,
        18.0,
        if app.show_lyrics_panel {
            palette.accent
        } else {
            palette.secondary
        },
        palette.text,
        &gettext(app.locale, "Lyrics"),
    )
    .clicked()
    {
        app.actions.push(Action::ToggleLyricsPanel);
    }
}

#[derive(Clone, Copy)]
struct DiceAnimState {
    started_at: Option<f64>,
    face: u8,
    target_face: u8,
}

impl Default for DiceAnimState {
    fn default() -> Self {
        Self {
            started_at: None,
            face: 2,
            target_face: 2,
        }
    }
}

fn random_dice_button(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    pending: bool,
    tooltip: &str,
) -> egui::Response {
    const ICON_SIZE: f32 = 18.0;
    const ROLL_DURATION: f64 = 0.46;
    const SHUFFLE_FACES: [u8; 7] = [2, 5, 1, 6, 3, 4, 2];

    let button_size = ICON_SIZE + theme::ICON_BUTTON_PAD;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(button_size), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), tooltip));

    let state_id = egui::Id::unique("random-dice-roll-state");
    let now = ui.input(|input| input.time);
    let mut anim = ui
        .ctx()
        .data(|data| data.get_temp::<DiceAnimState>(state_id))
        .unwrap_or_default();

    if response.clicked() {
        let current = anim.target_face;
        let pick = ((now * 997.0) as u8 % 5) + 1;
        let next = if pick >= current { pick + 1 } else { pick };
        anim.face = current;
        anim.target_face = next;
        anim.started_at = Some(now);
        ui.ctx().data_mut(|data| data.insert_temp(state_id, anim));
    }

    if ui.is_rect_visible(rect) {
        let animate =
            ui.ctx().input(|input| input.focused) && !crate::motion::reduced(ui.ctx());
        let elapsed = anim.started_at.map(|at| (now - at).max(0.0));
        let rolling = elapsed.is_some_and(|dt| dt < ROLL_DURATION);

        let (fx, fy, f_rot, bx, by, b_rot, f_face, b_set) = if animate && rolling {
            ui.ctx().request_repaint();
            let t = (elapsed.unwrap_or(0.0) / ROLL_DURATION) as f32;
            let decay = 1.0 - t;
            let osc = (t * std::f32::consts::PI * 6.0).sin();
            let hop = (t * std::f32::consts::PI).sin();
            let step = (t * 5.0) as usize;
            let f_face = if t > 0.78 {
                anim.target_face
            } else {
                SHUFFLE_FACES[(step + anim.face as usize) % SHUFFLE_FACES.len()]
            };
            let b_set = if t > 0.80 { 0 } else { step % 4 };
            (
                osc * 1.1 * decay,
                -1.6 * hop,
                osc * 0.32 * decay,
                -osc * 1.2 * decay,
                -1.2 * hop,
                -osc * 0.35 * decay,
                f_face,
                b_set,
            )
        } else if animate && pending {
            ui.ctx().request_repaint();
            let dt = elapsed.unwrap_or(now) as f32;
            let osc = (dt * std::f32::consts::PI * 6.0).sin();
            let step = (dt * 8.0) as usize;
            (
                osc * 0.65,
                -0.6 * osc.abs(),
                osc * 0.22,
                -osc * 0.7,
                -0.5 * osc.abs(),
                -osc * 0.24,
                SHUFFLE_FACES[step % SHUFFLE_FACES.len()],
                step % 4,
            )
        } else {
            if anim.face != anim.target_face {
                anim.face = anim.target_face;
                ui.ctx().data_mut(|data| data.insert_temp(state_id, anim));
            }
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, anim.face, 0)
        };

        let color = if response.hovered() || response.has_focus() {
            palette.text
        } else {
            palette.secondary
        };

        paint_animated_dices(
            ui.painter(),
            rect.center(),
            ICON_SIZE,
            color,
            (fx, fy, f_rot),
            (bx, by, b_rot),
            f_face,
            b_set,
        );
    }

    theme::focus_ring(ui, &response);
    response.on_hover_text(tooltip)
}

#[allow(clippy::too_many_arguments)]
fn paint_animated_dices(
    painter: &egui::Painter,
    center: egui::Pos2,
    icon_size: f32,
    color: Color32,
    front: (f32, f32, f32),
    back: (f32, f32, f32),
    front_face: u8,
    back_set: usize,
) {
    let scale = icon_size / 24.0;
    let origin = pos2(center.x - 12.0 * scale, center.y - 12.0 * scale);
    let to_screen = |p: Vec2| pos2(origin.x + p.x * scale, origin.y + p.y * scale);
    let stroke = egui::Stroke::new(2.0 * scale, color);
    let pip_r = 1.05 * scale;

    let (fx, fy, f_rot) = front;
    let (bx, by, b_rot) = back;
    let f_center = vec2(8.0 + fx, 16.0 + fy);
    let b_center = vec2(15.0 + bx, 8.9 + by);

    let rot = |v: Vec2, a: f32| {
        let (s, c) = a.sin_cos();
        vec2(v.x * c - v.y * s, v.x * s + v.y * c)
    };

    // Signed distance-style inside check for the front die (slightly expanded so
    // the back die's stroke cleanly meets the front die without opaque fill).
    let inside_front = |world: Vec2| -> bool {
        let local = rot(world - f_center, -f_rot);
        let half = 6.7;
        let r = 2.3;
        let qx = local.x.abs() - (half - r);
        let qy = local.y.abs() - (half - r);
        let outside = vec2(qx.max(0.0), qy.max(0.0)).length() + qx.max(qy).min(0.0) - r;
        outside < 0.0
    };

    // Back die perimeter, clipped transparently where occluded by the front die.
    let back_pts: Vec<Vec2> = rounded_square_points(5.6, 2.0, 8)
        .into_iter()
        .map(|p| b_center + rot(p, std::f32::consts::FRAC_PI_4 + b_rot))
        .collect();
    let n = back_pts.len();
    let mut segments: Vec<Vec<egui::Pos2>> = Vec::new();
    let mut current: Vec<egui::Pos2> = Vec::new();
    let bisect = |a: Vec2, b: Vec2, a_in: bool| {
        let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
        for _ in 0..8 {
            let mid = (lo + hi) * 0.5;
            let p = a + (b - a) * mid;
            if inside_front(p) == a_in {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        a + (b - a) * ((lo + hi) * 0.5)
    };
    for i in 0..n {
        let a = back_pts[i];
        let b = back_pts[(i + 1) % n];
        let a_in = inside_front(a);
        let b_in = inside_front(b);
        match (a_in, b_in) {
            (false, false) => {
                if current.is_empty() {
                    current.push(to_screen(a));
                }
                current.push(to_screen(b));
            }
            (false, true) => {
                if current.is_empty() {
                    current.push(to_screen(a));
                }
                current.push(to_screen(bisect(a, b, false)));
                segments.push(std::mem::take(&mut current));
            }
            (true, false) => {
                current.push(to_screen(bisect(a, b, true)));
                current.push(to_screen(b));
            }
            (true, true) => {}
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    // Merge wrap-around segment if the loop started and ended outside.
    if segments.len() >= 2
        && let (Some(first_pt), Some(last_pt)) = (
            segments.first().and_then(|s| s.first()).copied(),
            segments.last().and_then(|s| s.last()).copied(),
        )
        && (first_pt - last_pt).length() < 0.5
        && let Some(mut tail) = segments.pop()
    {
        tail.pop();
        tail.extend(segments.remove(0));
        segments.insert(0, tail);
    }
    for seg in segments {
        if seg.len() >= 2 {
            painter.add(egui::Shape::line(seg, stroke));
        }
    }

    // Back die pips.
    let back_pips: &[(f32, f32)] = match back_set {
        1 => &[(0.0, -2.0)],
        2 => &[(-2.0, -2.0), (0.0, -2.0), (2.0, -2.0)],
        3 => &[(-2.0, -2.0), (2.0, -2.0), (2.0, 2.0)],
        _ => &[(-1.9, -1.9), (2.1, -1.9)],
    };
    for &(px, py) in back_pips {
        let world = b_center + rot(vec2(px, py), std::f32::consts::FRAC_PI_4 + b_rot);
        if !inside_front(world) {
            painter.circle_filled(to_screen(world), pip_r, color);
        }
    }

    // Front die outline.
    let front_pts: Vec<egui::Pos2> = rounded_square_points(6.0, 2.0, 8)
        .into_iter()
        .map(|p| to_screen(f_center + rot(p, f_rot)))
        .collect();
    painter.add(egui::Shape::closed_line(front_pts, stroke));

    // Front die pips (1..=6).
    let front_pips: &[(f32, f32)] = match front_face {
        1 => &[(0.0, 0.0)],
        3 => &[(-2.4, 2.4), (0.0, 0.0), (2.4, -2.4)],
        4 => &[(-2.2, -2.2), (2.2, -2.2), (-2.2, 2.2), (2.2, 2.2)],
        5 => &[
            (-2.4, -2.4),
            (2.4, -2.4),
            (0.0, 0.0),
            (-2.4, 2.4),
            (2.4, 2.4),
        ],
        6 => &[
            (-2.3, -2.5),
            (2.3, -2.5),
            (-2.3, 0.0),
            (2.3, 0.0),
            (-2.3, 2.5),
            (2.3, 2.5),
        ],
        _ => &[(-2.2, 2.2), (2.2, -2.2)],
    };
    for &(px, py) in front_pips {
        let world = f_center + rot(vec2(px, py), f_rot);
        painter.circle_filled(to_screen(world), pip_r, color);
    }
}

/// Evenly sampled perimeter points of a centred rounded square `[-half, half]^2`.
fn rounded_square_points(half: f32, r: f32, corner_steps: usize) -> Vec<Vec2> {
    let inner = half - r;
    let corners = [
        (vec2(inner, -inner), -std::f32::consts::FRAC_PI_2, 0.0),
        (vec2(inner, inner), 0.0, std::f32::consts::FRAC_PI_2),
        (
            vec2(-inner, inner),
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
        (
            vec2(-inner, -inner),
            std::f32::consts::PI,
            std::f32::consts::PI * 1.5,
        ),
    ];
    let mut pts = Vec::with_capacity(corners.len() * (corner_steps + 1));
    for (c, a0, a1) in corners {
        for i in 0..=corner_steps {
            let a = a0 + (a1 - a0) * (i as f32 / corner_steps as f32);
            let (s, cs) = a.sin_cos();
            pts.push(vec2(c.x + r * cs, c.y + r * s));
        }
    }
    pts
}

#[cfg(test)]
mod player_bar_tint_tests {
    use super::*;
    use crate::theme::Palette;

    /// Run one frame at `time` and report the bar's actual fill.
    fn frame(ctx: &egui::Context, time: f64, panel: Color32, tint: Option<Color32>) -> Color32 {
        let mut fill = Color32::PLACEHOLDER;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                ..Default::default()
            },
            |ui| fill = eased_fill(ui.ctx(), panel, tint),
        );
        output.textures_delta.clear();
        fill
    }

    #[test]
    fn a_song_without_art_preserves_translucent_panel() {
        for panel in [
            Palette::dark().panel,
            Palette::light().panel,
            Color32::from_rgba_unmultiplied(80, 120, 180, 128),
        ] {
            let ctx = egui::Context::default();
            assert_eq!(frame(&ctx, 0.0, panel, None), panel);
            let art = Color32::from_rgb(200, 40, 90);
            assert_eq!(frame(&ctx, 0.1, panel, Some(art)).a(), panel.a());
            assert_eq!(frame(&ctx, 0.6, panel, Some(art)).a(), panel.a());
            assert_eq!(frame(&ctx, 0.7, panel, None).a(), panel.a());
            assert_eq!(frame(&ctx, 1.2, panel, None), panel);
        }
    }

    #[test]
    fn the_first_frame_shows_the_tint_without_fading_in() {
        let ctx = egui::Context::default();
        let panel = Palette::dark().panel;
        let art = Color32::from_rgb(200, 40, 90);
        assert_eq!(
            frame(&ctx, 0.0, panel, Some(art)),
            super::super::blend(panel, art, TINT_STRENGTH)
        );
    }

    #[test]
    fn first_art_after_an_untinted_frame_fades_in() {
        let ctx = egui::Context::default();
        let panel = Palette::dark().panel;
        let art = Color32::from_rgb(220, 140, 160);
        let target = super::super::blend(panel, art, TINT_STRENGTH);
        let fade = f64::from(TINT_FADE_SECONDS);

        assert_eq!(frame(&ctx, 0.0, panel, None), panel);
        assert_eq!(frame(&ctx, 0.1, panel, Some(art)), panel);
        let middle = frame(&ctx, 0.1 + fade / 2.0, panel, Some(art));
        assert_ne!(middle, panel);
        assert_ne!(middle, target);
        assert_eq!(frame(&ctx, 0.1 + fade, panel, Some(art)), target);
    }

    #[test]
    fn changing_songs_mid_fade_continues_from_the_visible_colour() {
        let ctx = egui::Context::default();
        let panel = Palette::dark().panel;
        let first = Color32::from_rgb(20, 40, 60);
        let second = Color32::from_rgb(220, 140, 160);
        let third = Color32::from_rgb(40, 230, 30);
        let first_fill = super::super::blend(panel, first, TINT_STRENGTH);
        let second_fill = super::super::blend(panel, second, TINT_STRENGTH);
        let third_fill = super::super::blend(panel, third, TINT_STRENGTH);
        let fade = f64::from(TINT_FADE_SECONDS);

        assert_eq!(frame(&ctx, 0.0, panel, Some(first)), first_fill);
        assert_eq!(frame(&ctx, 0.05, panel, Some(second)), first_fill);
        let middle = frame(&ctx, 0.2, panel, Some(second));
        assert_ne!(middle, first_fill);
        assert_ne!(middle, second_fill);
        assert_eq!(frame(&ctx, 0.2, panel, Some(third)), middle);
        assert_ne!(frame(&ctx, 0.2 + fade / 2.0, panel, Some(third)), middle);
        assert_eq!(frame(&ctx, 0.2 + fade, panel, Some(third)), third_fill);
    }

    #[test]
    fn a_new_session_does_not_reuse_the_previous_tint() {
        let ctx = egui::Context::default();
        let panel = Palette::dark().panel;
        let first = Color32::from_rgb(20, 40, 60);
        let second = Color32::from_rgb(220, 140, 160);
        let next_session = Color32::from_rgb(40, 230, 30);

        frame(&ctx, 0.0, panel, Some(first));
        frame(&ctx, 0.1, panel, Some(second));
        assert_ne!(
            frame(&ctx, 0.2, panel, Some(second)),
            super::super::blend(panel, second, TINT_STRENGTH)
        );

        end_tint_session(&ctx);
        assert_eq!(
            frame(&ctx, 0.21, panel, Some(next_session)),
            super::super::blend(panel, next_session, TINT_STRENGTH)
        );

        end_tint_session(&ctx);
        assert_eq!(frame(&ctx, 0.22, panel, None), panel);
    }

    /// However light or dark the cover or the theme's accent, the
    /// visualizer's colours stay in the band the theme's text reads against,
    /// and keep their hue.
    #[test]
    fn visualizer_colours_stay_behind_the_words() {
        let luminance = |colour: Color32| {
            let linear = egui::Rgba::from(colour);
            0.2126 * linear.r() + 0.7152 * linear.g() + 0.0722 * linear.b()
        };
        for base in [
            Color32::from_rgb(255, 240, 80),
            Color32::from_rgb(20, 30, 90),
            Color32::WHITE,
            Color32::BLACK,
            Color32::from_rgb(30, 215, 96),
        ] {
            let art = [[base.r(), base.g(), base.b()]];
            for (art, accent) in [(Some(&art[..]), Color32::RED), (None, base)] {
                for colour in vis_colours(art, accent, Color32::WHITE, true) {
                    assert!(
                        luminance(colour) <= DARK_CEILING + 0.01,
                        "{base:?} on dark: {colour:?}"
                    );
                }
                for colour in vis_colours(art, accent, Color32::BLACK, false) {
                    assert!(
                        (LIGHT_FLOOR - 0.01..=LIGHT_CEILING + 0.01).contains(&luminance(colour)),
                        "{base:?} on light: {colour:?}"
                    );
                }
            }
        }
        // A yellow cover stays yellow, only deeper.
        let low = vis_colours(Some(&[[255, 240, 80]]), Color32::RED, Color32::WHITE, true)[0];
        assert!(low.r() > low.b() && low.g() > low.b(), "{low:?}");
    }

    /// With colour from album art the bars take the cover's own colours,
    /// its accent at the bass and its last colour at the treble, and a grey
    /// cover's bars stay grey. Without, they turn the theme's accent.
    #[test]
    fn visualizer_sweeps_across_the_covers_colours() {
        let art = [[200, 40, 40], [40, 200, 60], [40, 40, 200]];
        let colours = vis_colours(Some(&art), Color32::WHITE, Color32::WHITE, true);
        assert_eq!(colours.len(), 3);
        let [red, green, blue] = [colours[0], colours[1], colours[2]];
        assert!(red.r() > red.g() && red.r() > red.b(), "{red:?}");
        assert!(green.g() > green.r() && green.g() > green.b(), "{green:?}");
        assert!(blue.b() > blue.r() && blue.b() > blue.g(), "{blue:?}");
        assert_eq!(swept(&colours, 0.0), red);
        assert_eq!(swept(&colours, 0.5), green);
        assert_eq!(swept(&colours, 1.0), blue);
        assert_eq!(swept(&colours[..1], 0.7), red);

        let spread = |c: Color32| c.r().max(c.g()).max(c.b()) - c.r().min(c.g()).min(c.b());
        for cover in [[150, 140, 140], [40, 20, 8]] {
            let grey = vis_colours(Some(&[cover]), Color32::RED, Color32::WHITE, true)[0];
            assert!(spread(grey) < 4, "{cover:?} stays grey: {grey:?}");
        }
        // A grey accent gives the bass to the cover's hue.
        let colours = vis_colours(
            Some(&[[150, 140, 140], [200, 40, 40]]),
            Color32::WHITE,
            Color32::WHITE,
            true,
        );
        assert!(colours[0].r() > colours[0].g() * 2, "{colours:?}");
        assert!(spread(colours[1]) < 24, "{colours:?}");

        let accent = Color32::from_rgb(30, 215, 96);
        assert_eq!(vis_colours(None, accent, Color32::WHITE, true).len(), 2);
    }

    /// A window too narrow for it loses the button, not the volume.
    #[test]
    fn the_full_screen_button_goes_when_the_bar_is_tight() {
        assert!(full_screen_button_fits(320.0));
        assert!(!full_screen_button_fits(200.0));
    }
}
