//! `libdiscord_dev`'s debug env knob reader, a stub in release builds.
//!
//! It reads the variable with `std::env::var_os`, logs "a debug env knob is
//! set but this release build ignores it" once, and returns `None`.
//!
//! Its shape is `fn(name: &str) -> Option<OsString>`, the result through the
//! return slot. The runtime hooks it to answer one knob with `var_os`'s own
//! result, so the value is allocated by Discord's allocator.

use crate::{
   Found,
   index::Index,
};

/// The message the stub logs, loaded only by the stub.
const IGNORED: &[u8] = b"a debug env knob is set but this release build ignores it";

/// The stub and the `var_os` it calls first.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct EnvKnob {
   pub knob:   usize,
   pub var_os: usize,
}

/// The one function that loads [`IGNORED`], and its first call, which reads
/// the variable before the stub decides to log.
pub fn env_knob(ix: &Index<'_>) -> Found<EnvKnob> {
   let knob = ix.literal(IGNORED).one("env knob stub")?;
   let calls = knob.calls();
   let &var_os = calls
      .first()
      .ok_or_else(|| format!("env knob stub {knob:?} calls nothing"))?;
   if calls.len() < 2 {
      return Err(format!(
         "env knob stub {knob:?} calls only {var_os:#x}, not var_os and the logger"
      ));
   }
   Ok(EnvKnob {
      knob: knob.start,
      var_os,
   })
}
