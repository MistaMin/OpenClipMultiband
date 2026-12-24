//! The history in a window of its own, at any size. It reads only the shared history ring and the
//! shared parameter mirror (never the `take_*` values the main editor consumes), so it runs next to
//! the main editor and keeps running with the main editor closed.

use std::sync::Arc;

use openplugin::core::editor::{DamageRect, DamageTracker, SizeRange};
use openplugin::core::{Editor, Frame};
use openplugin::dri::goodlookindri::scene::{Rect, Scene};
use openplugin::dri::SceneCanvas;

use super::theme::{load_theme, theme};
use super::{lane_targets, paint_history, settle_scales, HISTORY_COLS};
use crate::shared::{HistCol, Shared, HIST_LANES};

pub struct HistoryWindow {
    shared: Arc<Shared>,
    size: (u32, u32),
    canvas: SceneCanvas,
    damage: DamageTracker,
    cols: Vec<HistCol>,
    values: Vec<f32>,
    scales: [f32; HIST_LANES],
}

impl HistoryWindow {
    pub fn new(shared: Arc<Shared>) -> Self {
        let size = (900, 440);
        let values = shared.params();
        Self { shared, size, canvas: SceneCanvas::new(size.0 as f32, size.1 as f32), damage: DamageTracker::new(), cols: Vec::new(), values, scales: [0.0; HIST_LANES] }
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
        self.canvas = SceneCanvas::new(self.size.0 as f32, self.size.1 as f32);
        self.damage.add_all();
    }

    fn tick(&mut self, dt: f32) {
        // One column per pixel, up to everything the ring keeps.
        let want = (self.plot().2 as usize).saturating_sub(4).min(HISTORY_COLS);
        self.cols = self.shared.read_history(want);
        self.values = self.shared.params();
        settle_scales(&mut self.scales, &lane_targets(&self.cols, &self.values), dt);
        self.damage.add_all();
    }

    fn damage(&mut self) -> Option<Vec<DamageRect>> {
        self.damage.pending().map(<[DamageRect]>::to_vec)
    }

    fn render(&mut self, scale: f32) -> Frame<'_> {
        let t = theme(load_theme());
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let mut layer = Scene::new();
        layer.fill_rect(Rect::new(0.0, 0.0, w, h), t.bg, t.bg, true);
        let mut live = Scene::new();
        super::kit::plot(&mut live, t, self.plot());
        paint_history(&mut live, t, self.plot(), &self.cols, &self.values, &self.scales);
        let damage = self.damage.pending();
        let key = (u64::from(self.size.0) << 32) | u64::from(self.size.1);
        let frame = self.canvas.frame_damaged(scale, key, |dl| dl.append(layer), |dl| dl.append(live), damage);
        self.damage.clear();
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::super::theme::{load_theme, store_theme, theme, ThemeId};
    use super::*;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        crate::ui::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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
        let _lock = lock();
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
        let _lock = lock();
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

    /// At the widest window the history still has a column for every pixel (no blank start).
    #[test]
    fn widest_window_is_filled() {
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
