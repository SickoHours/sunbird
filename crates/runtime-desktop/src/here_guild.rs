//! The server of the channel on screen, for `Platform::here`. Desktop knows
//! only the channel, and Phoenix keys a channel's cache row
//! `<guild:020>:<channel:020>`, with a zero server for DMs.

use std::{
   collections::HashMap,
   path::Path,
   sync::{
      Mutex,
      PoisonError,
   },
};

/// Who holds a channel, as its cache row's key says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
   /// A DM or group DM, kept under server zero.
   Dm,
   Guild(u64),
}

/// Channels already looked up and who holds each. A channel's server never
/// changes, so answers stay; the map starts over past this many.
const KEPT: usize = 4096;
static KNOWN: Mutex<Option<HashMap<u64, Holder>>> = Mutex::new(None);

/// Who holds `channel` by its row's `key`, or none when it isn't `channel`'s
/// key.
fn holder_of_key(key: &str, channel: u64) -> Option<Holder> {
   let (guild, rest) = key.split_once(':')?;
   if rest.parse::<u64>().ok()? != channel {
      return None;
   }
   match guild.parse::<u64>().ok()? {
      0 => Some(Holder::Dm),
      guild => Some(Holder::Guild(guild)),
   }
}

/// The server holding `channel`, from its cache row; none for a DM or a
/// channel the cache doesn't hold (yet: that isn't remembered).
pub fn guild(database: &Path, channel: u64) -> Option<u64> {
   let known = KNOWN
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .and_then(|known| known.get(&channel).copied());
   match known.or_else(|| lookup(database, channel))? {
      Holder::Guild(guild) => Some(guild),
      Holder::Dm => None,
   }
}

/// Asks the cache who holds `channel`, and remembers the answer.
fn lookup(database: &Path, channel: u64) -> Option<Holder> {
   let rows = phoenix_runtime::store::query(
      database,
      "SELECT k FROM channels WHERE k LIKE ? LIMIT 1",
      &[format!("%:{channel:020}")],
   )
   .ok()?;
   let holder = holder_of_key(rows.first("k")?.text()?, channel)?;
   let mut guard = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
   let known = guard.get_or_insert_with(HashMap::new);
   if known.len() >= KEPT {
      known.clear();
   }
   known.insert(channel, holder);
   drop(guard);
   Some(holder)
}

#[cfg(test)]
mod tests {
   use super::{
      Holder,
      holder_of_key,
   };

   #[test]
   fn the_server_comes_from_the_channel_rows_key() {
      let key = format!("{:020}:{:020}", 112_233_445_566_778_899_u64, 7_u64);
      assert_eq!(holder_of_key(&key, 7), Some(Holder::Guild(112_233_445_566_778_899)));
      // DMs are kept under server zero.
      assert_eq!(holder_of_key(&format!("{:020}:{:020}", 0, 7), 7), Some(Holder::Dm));
      // Another channel's key, or no key at all, says nothing.
      assert_eq!(holder_of_key(&key, 8), None);
      assert_eq!(holder_of_key("garbage", 7), None);
      assert_eq!(holder_of_key("x:7", 7), None);
   }
}
