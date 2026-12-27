//! Bindings to native/shim.cpp (vendor encoder SDKs and GameInput).
#![allow(dead_code)]

use std::ffi::c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IrEncConfig {
    pub vendor: i32, // 1 nvenc, 2 amf, 3 vpl
    pub codec: i32,  // 0 h264, 1 hevc, 2 av1
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub gop_frames: u32,
    pub quality: i32,
    pub pipeline: i32,
}

pub type IrPacketFn = unsafe extern "C" fn(
    user: *mut c_void,
    data: *const u8,
    size: usize,
    keyframe: i32,
    frame_idx: u64,
);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IrPadState {
    pub connected: u32,
    pub buttons: u32,
    pub lx: f32,
    pub ly: f32,
    pub lt: f32,
    pub rt: f32,
    pub sony: u32,
    pub generation: u32,
}

pub const PAD_A: u32 = 1 << 0;
pub const PAD_B: u32 = 1 << 1;
pub const PAD_X: u32 = 1 << 2;
pub const PAD_Y: u32 = 1 << 3;
pub const PAD_UP: u32 = 1 << 4;
pub const PAD_DOWN: u32 = 1 << 5;
pub const PAD_LEFT: u32 = 1 << 6;
pub const PAD_RIGHT: u32 = 1 << 7;
pub const PAD_LB: u32 = 1 << 8;
pub const PAD_RB: u32 = 1 << 9;
pub const PAD_MENU: u32 = 1 << 10;
pub const PAD_VIEW: u32 = 1 << 11;
pub const PAD_SHARE: u32 = 1 << 12;
pub const PAD_GUIDE: u32 = 1 << 13;
pub const PAD_LS: u32 = 1 << 14;
pub const PAD_RS: u32 = 1 << 15;

unsafe extern "C" {
    pub fn ir_enc_create(
        device: *mut c_void,
        cfg: *const IrEncConfig,
        pool: *const *mut c_void,
        pool_count: i32,
        cb: IrPacketFn,
        user: *mut c_void,
        err: *mut u8,
        err_len: i32,
    ) -> *mut c_void;
    pub fn ir_enc_is_pipelined(h: *mut c_void) -> i32;
    pub fn ir_enc_encode(
        h: *mut c_void,
        slot: i32,
        frame_idx: u64,
        force_key: i32,
        more: i32,
    ) -> i32;
    pub fn ir_enc_flush(h: *mut c_void);
    pub fn ir_enc_last_error(h: *mut c_void, buf: *mut u8, len: i32) -> i32;
    pub fn ir_enc_destroy(h: *mut c_void);

    pub fn ir_preview(file: *mut c_void, size: u64, offset: u64, ticks: u64) -> *mut c_void;
    pub fn ir_pad_init() -> i32;
    /// 2: `wake` is signalled on input changes, 1: the caller has to poll, 0: failed.
    pub fn ir_pad_start(wake: *mut c_void) -> i32;
    pub fn ir_pad_poll(out: *mut IrPadState, open: u32) -> i32;
    pub fn ir_pad_rumble(low: f32, high: f32);
    pub fn ir_pad_shutdown();
}
