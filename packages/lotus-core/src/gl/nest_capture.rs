//! Asynchronous PBO readback for `win.captureNestFrame(...)`.
//!
//! Captures up to three compositor stages (`game`, `game-hud`, `full`) from
//! `scene_fbo` during a single composite pass without stalling the render thread,
//! then resolves on a subsequent frame once the GL fence signals.

use glow::HasContext;
use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureLayer {
    Game,
    GameHud,
    Full,
}

pub struct CapturedNestFrame {
    pub width: u32,
    pub height: u32,
    pub game: Option<Vec<u8>>,
    pub game_hud: Option<Vec<u8>>,
    pub full: Option<Vec<u8>>,
}

pub struct PendingCaptureRequest {
    pub want_game: bool,
    pub want_game_hud: bool,
    pub want_full: bool,
    pub tx: SyncSender<Result<CapturedNestFrame, String>>,
}

struct PboSlot {
    pbo: glow::Buffer,
    byte_len: usize,
}

struct InFlightCapture {
    width: u32,
    height: u32,
    game: Option<PboSlot>,
    game_hud: Option<PboSlot>,
    full: Option<PboSlot>,
    fence: glow::Fence,
    frames_waited: u32,
    tx: SyncSender<Result<CapturedNestFrame, String>>,
}

pub struct ActiveFrameCapture {
    pub want_game: bool,
    pub want_game_hud: bool,
    pub want_full: bool,
    pub width: u32,
    pub height: u32,
    game: Option<PboSlot>,
    game_hud: Option<PboSlot>,
    full: Option<PboSlot>,
    tx: SyncSender<Result<CapturedNestFrame, String>>,
}

impl ActiveFrameCapture {
    pub fn has_captured(&self, layer: CaptureLayer) -> bool {
        match layer {
            CaptureLayer::Game => self.game.is_some(),
            CaptureLayer::GameHud => self.game_hud.is_some(),
            CaptureLayer::Full => self.full.is_some(),
        }
    }

    pub fn capture_layer(
        &mut self,
        gl: &glow::Context,
        scene_fbo: glow::Framebuffer,
        layer: CaptureLayer,
    ) {
        if self.has_captured(layer) || self.width == 0 || self.height == 0 {
            return;
        }
        let byte_len = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4);
        if byte_len == 0 {
            return;
        }
        unsafe {
            let Ok(pbo) = gl.create_buffer() else {
                return;
            };
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
            gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, byte_len as i32, glow::STREAM_READ);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(scene_fbo));
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
            gl.read_pixels(
                0,
                0,
                self.width as i32,
                self.height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::BufferOffset(0),
            );
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);

            let slot = PboSlot { pbo, byte_len };
            match layer {
                CaptureLayer::Game => self.game = Some(slot),
                CaptureLayer::GameHud => self.game_hud = Some(slot),
                CaptureLayer::Full => self.full = Some(slot),
            }
        }
    }
}

#[derive(Default)]
pub struct NestCaptureQueue {
    pending: VecDeque<PendingCaptureRequest>,
    in_flight: Option<InFlightCapture>,
}

impl NestCaptureQueue {
    pub fn enqueue(&mut self, req: PendingCaptureRequest) {
        self.pending.push_back(req);
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn has_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn begin_frame(&mut self, width: u32, height: u32) -> Option<ActiveFrameCapture> {
        if self.in_flight.is_some() || width == 0 || height == 0 {
            return None;
        }
        let req = self.pending.pop_front()?;
        Some(ActiveFrameCapture {
            want_game: req.want_game,
            want_game_hud: req.want_game_hud,
            want_full: req.want_full,
            width,
            height,
            game: None,
            game_hud: None,
            full: None,
            tx: req.tx,
        })
    }

    pub fn finish_frame(&mut self, gl: &glow::Context, active: ActiveFrameCapture) {
        unsafe {
            let fence = match gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0) {
                Ok(f) if !f.0.is_null() => f,
                _ => {
                    Self::delete_slots(gl, active.game, active.game_hud, active.full);
                    let _ = active
                        .tx
                        .send(Err("captureNestFrame: failed to create GL sync fence".into()));
                    return;
                }
            };
            gl.flush();
            self.in_flight = Some(InFlightCapture {
                width: active.width,
                height: active.height,
                game: active.game,
                game_hud: active.game_hud,
                full: active.full,
                fence,
                frames_waited: 0,
                tx: active.tx,
            });
        }
    }

    /// Poll in-flight PBO readback without stalling; returns `true` if still waiting.
    pub fn poll_in_flight(&mut self, gl: &glow::Context) -> bool {
        let Some(mut inflight) = self.in_flight.take() else {
            return false;
        };
        unsafe {
            let timeout_ns = if inflight.frames_waited >= 3 {
                50_000_000
            } else {
                0
            };
            let status = gl.client_wait_sync(inflight.fence, 0, timeout_ns);
            if status == glow::WAIT_FAILED {
                gl.delete_sync(inflight.fence);
                Self::delete_slots(gl, inflight.game, inflight.game_hud, inflight.full);
                let _ = inflight
                    .tx
                    .send(Err("captureNestFrame: GL fence wait failed".into()));
                return false;
            }
            let ready = status == glow::ALREADY_SIGNALED || status == glow::CONDITION_SATISFIED;
            if !ready {
                inflight.frames_waited = inflight.frames_waited.saturating_add(1);
                self.in_flight = Some(inflight);
                return true;
            }
            gl.delete_sync(inflight.fence);

            let w = inflight.width;
            let h = inflight.height;
            let game = inflight.game.map(|s| Self::read_and_flip(gl, s, w, h));
            let game_hud = inflight.game_hud.map(|s| Self::read_and_flip(gl, s, w, h));
            let full = inflight.full.map(|s| Self::read_and_flip(gl, s, w, h));

            let _ = inflight.tx.send(Ok(CapturedNestFrame {
                width: w,
                height: h,
                game,
                game_hud,
                full,
            }));
            false
        }
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        if let Some(inflight) = self.in_flight.take() {
            unsafe {
                gl.delete_sync(inflight.fence);
                Self::delete_slots(gl, inflight.game, inflight.game_hud, inflight.full);
            }
            let _ = inflight
                .tx
                .send(Err("captureNestFrame: window destroyed".into()));
        }
        while let Some(req) = self.pending.pop_front() {
            let _ = req
                .tx
                .send(Err("captureNestFrame: window destroyed".into()));
        }
    }

    unsafe fn delete_slots(
        gl: &glow::Context,
        a: Option<PboSlot>,
        b: Option<PboSlot>,
        c: Option<PboSlot>,
    ) {
        for slot in [a, b, c].into_iter().flatten() {
            gl.delete_buffer(slot.pbo);
        }
    }

    unsafe fn read_and_flip(
        gl: &glow::Context,
        slot: PboSlot,
        width: u32,
        height: u32,
    ) -> Vec<u8> {
        let mut raw = vec![0u8; slot.byte_len];
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(slot.pbo));
        gl.get_buffer_sub_data(glow::PIXEL_PACK_BUFFER, 0, &mut raw);
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
        gl.delete_buffer(slot.pbo);
        flip_rgba_vertical(raw, width, height)
    }
}

/// Flip tightly-packed RGBA8 buffer vertically (OpenGL bottom-up -> top-down).
pub fn flip_rgba_vertical(mut buf: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
    let row_bytes = (width as usize).saturating_mul(4);
    let h = height as usize;
    if row_bytes == 0 || h <= 1 || buf.len() < row_bytes * h {
        return buf;
    }
    for y in 0..(h / 2) {
        let top_start = y * row_bytes;
        let bot_start = (h - 1 - y) * row_bytes;
        let (top_half, bot_half) = buf.split_at_mut(bot_start);
        top_half[top_start..top_start + row_bytes]
            .swap_with_slice(&mut bot_half[..row_bytes]);
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::flip_rgba_vertical;

    #[test]
    fn flip_rgba_vertical_swaps_rows() {
        let top = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let bot = vec![9, 10, 11, 12, 13, 14, 15, 16];
        let mut img = Vec::new();
        img.extend_from_slice(&top);
        img.extend_from_slice(&bot);
        let flipped = flip_rgba_vertical(img, 2, 2);
        assert_eq!(&flipped[..8], &bot[..]);
        assert_eq!(&flipped[8..], &top[..]);
    }
}
