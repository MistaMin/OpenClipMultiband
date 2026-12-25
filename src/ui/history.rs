//! The history in a window of its own, at any size. It reads only the shared history ring and the
//! shared parameter mirror (never the `take_*` values the main editor consumes), so it runs next to
//! the main editor and keeps running with the main editor closed.

use std::sync::Arc;

use openplugin::core::editor::{DamageRect, DamageTracker, SizeRange};
use openplugin::core::{Editor, Frame};
use openplugin::dri::goodlookindri::scene::{Rect, Scene};
use super::fast::Canvas;

use super::theme::{load_theme, theme, ThemeId};
use super::{lane_targets, paint_history, settle_scales, HISTORY_COLS};
use crate::shared::{HistCol, Shared, HIST_LANES};

fn bits_eq(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn cols_eq(a: &[HistCol], b: &[HistCol]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.iter().flatten().zip(y.iter().flatten()).all(|(u, v)| u.to_bits() == v.to_bits()))
}

pub struct HistoryWindow {
    shared: Arc<Shared>,
    size: (u32, u32),
    canvas: Canvas,
    damage: DamageTracker,
    cols: Vec<HistCol>,
    values: Vec<f32>,
    scales: [f32; HIST_LANES],
    /// The theme of the last tick.
    theme: ThemeId,
    /// The scale asked for when another one was found while painting or the first frame at a new scale, and what the canvas made of it.
    own_scale: (f32, f32),
}

impl HistoryWindow {
    pub fn new(shared: Arc<Shared>) -> Self {
        let size = (900, 440);
        let values = shared.params();
        let theme = load_theme();
        Self { shared, size, canvas: Canvas::new(size.0 as f32, size.1 as f32), damage: DamageTracker::new(), cols: Vec::new(), values, scales: [0.0; HIST_LANES], theme, own_scale: (0.0, 0.0) }
    }

    fn plot(&self) -> (f32, f32, f32, f32) {
        (8.0, 8.0, self.size.0 as f32 - 16.0, self.size.1 as f32 - 16.0)
    }
}

impl Editor for HistoryWindow {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The window reads the parameters from the shared mirror on every tick.
    fn param_changed(&mut self, _index: usize, _plain: f32) {}

    fn size_range(&self) -> SizeRange {
        SizeRange::between((360, 220), (4096, 2400))
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.size = (width.max(360), height.max(220));
        self.canvas = Canvas::new(self.size.0 as f32, self.size.1 as f32);
        self.damage.add_all();
    }

    fn tick(&mut self, dt: f32) {
        // One column per pixel, up to everything the ring keeps.
        let want = (self.plot().2 as usize).saturating_sub(4).min(HISTORY_COLS);
        let cols = self.shared.read_history(want);
        let values = self.shared.params();
        let mut scales = self.scales;
        settle_scales(&mut scales, &lane_targets(&cols, &values), dt);
        let theme = load_theme();
        // Damage only when the theme, columns, parameters or settled scales changed bits.
        if theme != self.theme || !cols_eq(&cols, &self.cols) || !bits_eq(&values, &self.values) || !bits_eq(&scales, &self.scales) {
            self.damage.add_all();
            (self.cols, self.values, self.scales) = (cols, values, scales);
            self.theme = theme;
        }
    }

    fn damage(&mut self) -> Option<Vec<DamageRect>> {
        self.damage.pending().map(<[DamageRect]>::to_vec)
    }

    fn render(&mut self, scale: f32) -> Frame<'_> {
        let _one = super::fast::SCENE.lock().unwrap_or_else(|p| p.into_inner());
        if self.own_scale.0 == scale {
            openplugin::dri::goodlookindri::hardware::set_device_scale(self.own_scale.1);
        }
        let t = theme(load_theme());
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let mut layer = Scene::new();
        layer.fill_rect(Rect::new(0.0, 0.0, w, h), t.bg, t.bg, true);
        let mut live = Scene::new();
        super::kit::plot(&mut live, t, self.plot());
        paint_history(&mut live, t, self.plot(), &self.cols, &self.values, &self.scales);
        let damage = self.damage.pending();
        let key = (u64::from(self.size.0) << 32) | u64::from(self.size.1);
        let built_at = openplugin::dri::goodlookindri::hardware::device_scale();
        let mut own = built_at;
        let frame = self.canvas.frame_damaged(
            scale,
            key,
            |dl| dl.append(layer),
            |dl| {
                own = openplugin::dri::goodlookindri::hardware::device_scale();
                dl.append(live)
            },
            damage,
        );
        // The first frame at a scale, or one built at another: once more at our own.
        if self.own_scale.0 != scale || built_at != own {
            self.own_scale = (scale, own);
            self.damage.add_all();
        } else {
            self.damage.clear();
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::super::theme::{load_theme, store_theme, theme, ThemeId};
    use super::*;
    use crate::ui::SCALE_LOCK;
    use openplugin::core::{EditorHost, EditorState};

    fn asks(e: &mut impl Editor) -> bool {
        e.damage().is_none_or(|d| !d.is_empty())
    }

    struct RestoreTheme(ThemeId);
    impl Drop for RestoreTheme {
        fn drop(&mut self) {
            store_theme(self.0);
        }
    }

    /// Baseline render: the plate is painted live, over the cached background.
    fn render_live_plate(w: &mut HistoryWindow, scale: f32) -> Vec<u32> {
        let t = theme(load_theme());
        let (width, height) = (w.size.0 as f32, w.size.1 as f32);
        let mut layer = Scene::new();
        layer.fill_rect(Rect::new(0.0, 0.0, width, height), t.bg, t.bg, true);
        let mut live = Scene::new();
        super::super::kit::plot(&mut live, t, w.plot());
        paint_history(&mut live, t, w.plot(), &w.cols, &w.values, &w.scales);
        let damage = w.damage.pending();
        let key = (u64::from(w.size.0) << 32) | u64::from(w.size.1);
        let frame = w.canvas.frame_damaged(scale, key, |dl| dl.append(layer), |dl| dl.append(live), damage);
        w.damage.clear();
        frame.pixels.to_vec()
    }

    fn feed(shared: &Shared, cols: usize) {
        let mut col = [[0.0f32; 4]; crate::shared::HIST_LANES];
        for j in 0..cols {
            for (lane, c) in col.iter_mut().enumerate() {
                let a = 0.5 + 0.4 * ((j + 17 * lane) as f32 * 0.07).sin().abs();
                *c = [-a, a, -a.min(0.7), a.min(0.7)];
            }
            shared.push_history(&col);
        }
    }

    /// A theme change must repaint the pop-out's plot as the baseline does: live.
    #[test]
    fn theme_change_repaints_plot_like_baseline() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = load_theme();
        let _restore = RestoreTheme(old);
        store_theme(ThemeId::Light);
        let shared = Arc::new(Shared::default());
        feed(&shared, 900);
        let mut w = HistoryWindow::new(shared.clone());
        let mut reference = HistoryWindow::new(shared);
        for win in [&mut w, &mut reference] {
            win.tick(1.0 / 30.0);
        }
        let _ = w.render(1.0);
        let _ = render_live_plate(&mut reference, 1.0);
        store_theme(ThemeId::Dark);
        w.tick(1.0 / 30.0);
        reference.tick(1.0 / 30.0);
        let got = w.render(1.0).pixels.to_vec();
        let want = render_live_plate(&mut reference, 1.0);
        let diff = got.iter().zip(&want).filter(|(a, b)| a != b).count();
        assert_eq!(diff, 0, "{diff} pixels differ from the live plate after a theme change");
    }

    #[test]
    fn resizes_and_draws_from_shared_state_alone() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared = Arc::new(Shared::default());
        let mut col = [[0.0f32; 4]; crate::shared::HIST_LANES];
        for c in col.iter_mut() {
            *c = [-1.2, 1.2, -0.7, 0.7];
        }
        for _ in 0..2000 {
            shared.push_history(&col);
        }
        let mut w = HistoryWindow::new(shared);
        w.resize(1400, 700);
        w.tick(1.0 / 30.0);
        assert_eq!(w.size(), (1400, 700));
        assert_eq!(w.cols.len(), (1400 - 16 - 4).min(HISTORY_COLS));
        let f = w.render(1.0);
        assert_eq!((f.width, f.height), (1400, 700));
        w.resize(10, 10);
        assert_eq!(w.size(), (360, 220), "kept above the minimum");
    }

    /// A shared ring with some history on it, as the scale tests need.
    fn shared_with_history() -> Arc<Shared> {
        let shared = Arc::new(Shared::default());
        let mut col = [[0.0f32; 4]; crate::shared::HIST_LANES];
        for c in col.iter_mut() {
            *c = [-1.2, 1.2, -0.7, 0.7];
        }
        for _ in 0..2000 {
            shared.push_history(&col);
        }
        shared
    }

    /// A window with history on it, as the scale tests need.
    fn window_with_history() -> HistoryWindow {
        let mut w = HistoryWindow::new(shared_with_history());
        w.tick(1.0 / 30.0);
        w
    }

    /// The page at 2.0 beside the pop-out at 1.0.
    fn page_with_history(shared: Arc<Shared>) -> crate::ui::ClipEditor {
        let mut e = crate::ui::ClipEditor::new(EditorHost::detached());
        e.bind(Some(shared as EditorState));
        e
    }

    /// At rest a theme change asks for a frame and draws what an always-marked window draws.
    #[test]
    fn theme_change_at_rest_repaints_like_an_always_marked_window() {
        struct Restore(ThemeId);
        impl Drop for Restore {
            fn drop(&mut self) {
                store_theme(self.0);
            }
        }
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = load_theme();
        let _restore = Restore(old);
        store_theme(old);
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let mut w = window_with_history();
        let mut marked = window_with_history();
        {
            let f = w.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        marked.damage.add_all();
        {
            let f = marked.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        w.damage.clear();
        w.tick(1.0 / 30.0);
        assert!(!asks(&mut w), "at rest the window must not ask for a frame");
        store_theme(old.next());
        w.tick(1.0 / 30.0);
        assert!(asks(&mut w), "a theme change must ask for a frame");
        let got = {
            let f = w.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        marked.damage.add_all();
        let want = {
            let f = marked.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        assert_eq!(got, want, "a theme change must draw what an always-marked window draws");
    }

    /// A render before the next tick must not note the new theme: the tick still marks it.
    #[test]
    fn theme_change_render_before_tick_still_marks_on_tick() {
        struct Restore(ThemeId);
        impl Drop for Restore {
            fn drop(&mut self) {
                store_theme(self.0);
            }
        }
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = load_theme();
        let _restore = Restore(old);
        store_theme(old);
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let mut w = window_with_history();
        let mut marked = window_with_history();
        {
            let f = w.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        marked.damage.add_all();
        {
            let f = marked.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        w.damage.clear();
        store_theme(old.next());
        // The host renders before the next tick: nothing is marked, so the old picture stays.
        {
            let f = w.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        marked.damage.add_all();
        {
            let f = marked.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        w.tick(1.0 / 30.0);
        assert!(asks(&mut w), "the tick after a theme change must ask for a frame");
        marked.tick(1.0 / 30.0);
        let got = {
            let f = w.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        marked.damage.add_all();
        let want = {
            let f = marked.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        assert_eq!(got, want, "the tick must draw what an always-marked window draws");
    }

    /// A frame after a scale change is a whole frame, equal to a fresh window's picture.
    #[test]
    fn scale_change_frame_equals_a_fresh_window() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let mut w = window_with_history();
        {
            let f = w.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        {
            let f = w.render(2.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        // A tick with nothing new asks for a frame.
        w.tick(1.0 / 30.0);
        assert!(asks(&mut w), "the window must ask for a frame");
        let got = {
            let f = w.render(2.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        let mut fresh = window_with_history();
        let _ = fresh.render(2.0);
        let want = fresh.render(2.0);
        assert_eq!(got, want.pixels.to_vec(), "the frame after a scale change must equal a fresh window's");
    }

    /// Page at 2.0 and pop-out at 1.0 at rest: the pop-out stops asking and its last picture is right.
    #[test]
    fn two_windows_at_rest_stop_asking_and_pop_out_is_right() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let shared = shared_with_history();
        let mut page = page_with_history(shared.clone());
        let mut pop = HistoryWindow::new(shared.clone());
        page.tick(1.0 / 30.0);
        pop.tick(1.0 / 30.0);
        let _ = page.render(2.0);
        let mut last = {
            let f = pop.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        let mut pop_frames = 1;
        for _ in 0..20 {
            page.tick(1.0 / 30.0);
            pop.tick(1.0 / 30.0);
            if asks(&mut pop) {
                let f = pop.render(1.0);
                assert!(!f.pixels.is_empty(), "no frame was drawn");
                last = f.pixels.to_vec();
                pop_frames += 1;
            }
            if asks(&mut page) {
                let _ = page.render(2.0);
            }
        }
        assert!(pop_frames <= 3, "the pop-out asked for {pop_frames} frames at rest");
        assert!(!asks(&mut pop), "the pop-out must stop asking at rest");
        let mut fresh = HistoryWindow::new(shared);
        fresh.tick(1.0 / 30.0);
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let _ = fresh.render(1.0);
        let want = fresh.render(1.0);
        assert_eq!(last, want.pixels.to_vec(), "the pop-out's last picture must be right");
    }

    /// New history every tick, page at 2.0 and pop-out at 1.0: every pop-out frame from the second equals one drawn alone.
    #[test]
    fn two_windows_with_new_history_keep_the_pop_out_right() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let shared = shared_with_history();
        let mut page = page_with_history(shared.clone());
        let mut pop = HistoryWindow::new(shared.clone());
        let mut alone = HistoryWindow::new(shared.clone());
        page.tick(1.0 / 30.0);
        pop.tick(1.0 / 30.0);
        alone.tick(1.0 / 30.0);
        let _ = page.render(2.0);
        {
            let f = pop.render(1.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
        }
        let mut pop_frame = 1;
        for round in 0..20 {
            let mut col = [[0.0f32; 4]; HIST_LANES];
            for (lane, c) in col.iter_mut().enumerate() {
                let a = 0.5 + 0.3 * ((round * 7 + lane * 3) as f32 * 0.11).sin();
                let o = a.min(0.7);
                *c = [-a, a, -o, o];
            }
            shared.push_history(&col);
            page.tick(1.0 / 30.0);
            pop.tick(1.0 / 30.0);
            alone.tick(1.0 / 30.0);
            openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
            let want = {
                let f = alone.render(1.0);
                assert!(!f.pixels.is_empty(), "no frame was drawn");
                f.pixels.to_vec()
            };
            if asks(&mut page) {
                let _ = page.render(2.0);
            }
            assert!(asks(&mut pop), "new history must ask the pop-out for a frame");
            let got = {
                let f = pop.render(1.0);
                assert!(!f.pixels.is_empty(), "no frame was drawn");
                f.pixels.to_vec()
            };
            pop_frame += 1;
            if pop_frame >= 2 {
                assert_eq!(got, want, "pop-out frame {pop_frame} differs from one drawn alone");
            }
        }
    }

    /// A capped scale (4096x2400 at 3x) settles in at most 2 frames and equals a fresh window's picture.
    #[test]
    fn capped_scale_pop_out_stops_and_is_right() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let mut w = window_with_history();
        w.resize(4096, 2400);
        w.tick(1.0 / 30.0);
        let mut last = {
            let f = w.render(3.0);
            assert!(!f.pixels.is_empty(), "no frame was drawn");
            f.pixels.to_vec()
        };
        let mut frames = 0;
        for _ in 0..20 {
            w.tick(1.0 / 30.0);
            if asks(&mut w) {
                let f = w.render(3.0);
                assert!(!f.pixels.is_empty(), "no frame was drawn");
                last = f.pixels.to_vec();
                frames += 1;
            }
        }
        assert!(frames <= 2, "the capped pop-out drew {frames} more frames at rest");
        assert!(!asks(&mut w), "the capped pop-out must stop asking");
        let mut fresh = window_with_history();
        fresh.resize(4096, 2400);
        fresh.tick(1.0 / 30.0);
        let _ = fresh.render(3.0);
        let want = fresh.render(3.0);
        assert_eq!(last, want.pixels.to_vec(), "the capped pop-out's picture must equal a fresh window's second render");
    }

    /// While another thread holds SCENE, render waits; once released, its picture is right.
    #[test]
    fn render_waits_for_the_scene_lock_and_draws_the_right_picture() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        openplugin::dri::goodlookindri::hardware::set_device_scale(1.0);
        let shared = shared_with_history();
        let mut w = HistoryWindow::new(shared.clone());
        w.tick(1.0 / 30.0);
        let mut fresh = HistoryWindow::new(shared);
        fresh.tick(1.0 / 30.0);
        let _ = fresh.render(2.0);
        let want = fresh.render(2.0).pixels.to_vec();
        let held = crate::ui::fast::SCENE.lock().unwrap_or_else(|p| p.into_inner());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let frame = w.render(2.0);
            tx.send(frame.pixels.to_vec()).unwrap();
        });
        started_rx.recv_timeout(std::time::Duration::from_secs(10)).expect("render thread did not start");
        assert!(rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "render did not wait for SCENE");
        drop(held);
        let got = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("render did not finish after SCENE was released");
        handle.join().unwrap();
        assert!(got == want, "the picture after waiting for SCENE differs from a fresh window's");
    }

    /// A tick with no new data marks nothing, so the window keeps its frame.
    #[test]
    fn idle_tick_marks_nothing() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared = Arc::new(Shared::default());
        let mut col = [[0.0f32; 4]; crate::shared::HIST_LANES];
        for c in col.iter_mut() {
            *c = [-1.2, 1.2, -0.7, 0.7];
        }
        for _ in 0..2000 {
            shared.push_history(&col);
        }
        let mut w = HistoryWindow::new(shared);
        w.tick(1.0 / 30.0);
        // The first tick paints: everything is marked.
        assert!(w.damage.pending().is_none(), "the first tick must paint");
        w.damage.clear();
        w.tick(1.0 / 30.0);
        // Nothing changed: nothing is marked.
        assert!(w.damage.is_clean(), "an idle tick must not damage");
        assert!(!asks(&mut w), "an idle tick must not ask for a frame");
    }

    /// History changes are compared by bits: -0.0 differs from 0.0, and a NaN rests.
    #[test]
    fn changes_are_compared_by_bits() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared = Arc::new(Shared::default());
        let mut col = [[-0.0f32; 4]; HIST_LANES];
        col[0] = [f32::NAN, -0.0, 0.0, -0.0];
        shared.push_history(&col);
        let mut w = HistoryWindow::new(shared.clone());
        w.tick(1.0 / 30.0);
        w.damage.clear();
        w.tick(1.0 / 30.0);
        assert!(!asks(&mut w), "a NaN and -0.0 at rest must not ask for a frame");
        col[0] = [f32::NAN, 0.0, 0.0, -0.0];
        shared.push_history(&col);
        w.tick(1.0 / 30.0);
        assert!(asks(&mut w), "0.0 and -0.0 are different bits");
    }

    /// At the widest window the history still has a column for every pixel (no blank start).
    #[test]
    fn widest_window_is_filled() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared = Arc::new(Shared::default());
        let col = [[-0.5f32, 0.5, -0.4, 0.4]; crate::shared::HIST_LANES];
        for _ in 0..crate::shared::HIST_COLS + 100 {
            shared.push_history(&col);
        }
        let mut w = HistoryWindow::new(shared);
        let max = w.size_range().max;
        w.resize(max.0, max.1);
        w.tick(1.0 / 30.0);
        assert_eq!(w.cols.len(), w.plot().2 as usize - 4, "every pixel of the widest window has history");
    }
}
