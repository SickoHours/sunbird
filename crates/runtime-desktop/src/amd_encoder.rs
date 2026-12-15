//! Keeps screen share and camera video off AMD's AMF encoder.
//!
//! On some AMD cards and drivers the AMF Direct3D 11 encoder sends streams
//! that viewers see as green smears and torn lines. Discord's media engine
//! already takes a deny list from `LIBDISCORD_VIDEO_DENY_ENCODERS`, but the
//! release build reads it through `libdiscord_dev`'s env knob stub, which
//! drops every value. The Staff Unlock's `DevTools` override works, but only
//! while staff mode is on.
//!
//! With the switch on, this sets the variable to `amd-dx11` unless the user
//! already set it, and hooks the stub to answer that one knob with what
//! `var_os` read. Every other knob still goes through the stub. The engine
//! reads the list once when it starts, so the switch takes a restart.

use std::{
   ffi::c_void,
   slice,
   sync::OnceLock,
};

use phoenix_hook::image::Image;

/// The knob Discord's video engine reads its encoder deny list from.
const KNOB: &str = "LIBDISCORD_VIDEO_DENY_ENCODERS";
/// The encoder backend name the engine logs and matches for AMF on D3D11.
const AMD_DX11: &str = "amd-dx11";

/// `fn(name: &str) -> Option<OsString>`, the result through the return slot
/// in the first argument and the slot handed back in `rax`. Both the stub
/// and `std::env::var_os` take this shape.
type KnobFn = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> *mut c_void;

static ORIGINAL: OnceLock<KnobFn> = OnceLock::new();
static VAR_OS: OnceLock<KnobFn> = OnceLock::new();

/// Sets the deny list and hooks the stub, from [`crate::prepare`] before the
/// voice engine starts.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if std::env::var_os(KNOB).is_none() {
      // SAFETY: `prepare` runs on Discord's main thread before Discord starts
      // the threads that read the environment.
      unsafe { std::env::set_var(KNOB, AMD_DX11) };
   }
   let found = match crate::located::get("locate::env_knob", || {
      phoenix_sigs::locate::env_knob::env_knob(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("amd encoder: {err}, leaving the AMD encoder on");
         return;
      },
   };
   // SAFETY: `knob_detour` has the stub's exact signature, and `var_os` is
   // the call the stub makes with its own arguments.
   let original = match unsafe { image.hook_entry(found.knob, knob_detour as *const () as usize) } {
      Ok(original) => original,
      Err(err) => {
         log::warn!("amd encoder: env knob hook failed: {err}");
         return;
      },
   };
   // SAFETY: both addresses are functions of type `KnobFn`: the trampoline
   // replays the stub's prologue, and `var_os` is its first callee.
   unsafe {
      let _ = ORIGINAL.set(std::mem::transmute::<usize, KnobFn>(original));
      let _ = VAR_OS.set(std::mem::transmute::<usize, KnobFn>(found.var_os));
   }
   log::info!(
      "amd encoder: hooked env knob @ {:#x}, {KNOB}={}",
      found.knob,
      std::env::var(KNOB).unwrap_or_default()
   );
}

/// Answers [`KNOB`] with `var_os`, and hands every other knob to the stub.
unsafe extern "C" fn knob_detour(out: *mut c_void, name: *const u8, len: usize) -> *mut c_void {
   // SAFETY: the stub's caller passes a `&str`.
   let wanted = !name.is_null() && unsafe { slice::from_raw_parts(name, len) } == KNOB.as_bytes();
   let call = if wanted { VAR_OS.get() } else { None }.or_else(|| ORIGINAL.get());
   call.map_or_else(
      || {
         // Only between the hook going in and `install` setting both, while
         // `prepare` still holds Discord's threads back. `None` is `-1` in
         // the slot's first word, as the stub writes it.
         // SAFETY: `out` is the caller's return slot.
         unsafe { out.cast::<i64>().write(-1) };
         out
      },
      // SAFETY: same arguments as the stub's own call to `var_os`, or the
      // stub itself.
      |call| unsafe { call(out, name, len) },
   )
}
