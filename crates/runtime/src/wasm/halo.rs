//! The `halo` import, Halo's private build only: drawn messages for
//! decorators, saving into the downloads folder, and local message marks.

use serde_json::Value as Json;
use wasmtime::component::{
   Accessor,
   HasSelf,
};

use crate::{
   permissions::Permission,
   wasm::{
      Guest,
      bindings::sunbird::plugin::{
         halo,
         halo_downloads,
      },
      imports::{
         SAVE_MOST,
         owner,
         save_name,
      },
      session::off_thread,
   },
};

/// A snowflake, which Discord writes as a string or a number.
fn snowflake(value: Option<&Json>) -> Option<u64> {
   match value? {
      Json::String(text) => text.parse().ok(),
      Json::Number(number) => number.as_u64(),
      _ => None,
   }
   .filter(|&id| id != 0)
}

/// What a decorator needs of a drawn message's JSON.
fn drawn_of(json: &str) -> Option<halo::Drawn> {
   let message: Json = serde_json::from_str(json).ok()?;
   Some(halo::Drawn {
      channel: snowflake(message.get("channel_id"))?,
      guild:   snowflake(message.get("guild_id")),
      author:  snowflake(message.get("author").and_then(|author| author.get("id"))),
      content: message.get("content").and_then(Json::as_str).unwrap_or_default().to_owned(),
   })
}

/// Message `id` as Discord last drew it, for a plugin holding the `gateway` grant. Both
/// `halo.drawn-message` and `stores.drawn-message` answer from here.
pub(crate) fn drawn(guest: &Guest, id: u64) -> Option<halo::Drawn> {
   if !guest.plugin.permissions.allows(Permission::Gateway) {
      return None;
   }
   drawn_of(&crate::platform()?.drawn_message(id)?)
}

impl halo::Host for Guest {
   fn drawn_message(&mut self, id: u64) -> Option<halo::Drawn> {
      drawn(self, id)
   }

   fn mark_local(&mut self, channel: u64, id: u64) -> bool {
      if !self.plugin.permissions.allows(Permission::Rewrite) {
         return false;
      }
      let marked = crate::local_marks::mark(channel, id);
      if !marked {
         log::warn!("[{}] mark-local refused (id 0 or {} marks held)", self.plugin.name, crate::local_marks::MOST);
      }
      marked
   }

   fn unmark_local(&mut self, id: u64) {
      if self.plugin.permissions.allows(Permission::Rewrite) {
         crate::local_marks::unmark(id);
      }
   }
}

impl<T: Send> halo::HostWithStore<T> for HasSelf<Guest> {
   async fn save_download(
      accessor: &Accessor<T, Self>,
      name: String,
      bytes: Vec<u8>,
   ) -> Result<String, String> {
      save(accessor, name, bytes).await
   }
}

impl halo_downloads::Host for Guest {}

impl<T: Send> halo_downloads::HostWithStore<T> for HasSelf<Guest> {
   async fn save(accessor: &Accessor<T, Self>, name: String, bytes: Vec<u8>) -> Result<String, String> {
      save(accessor, name, bytes).await
   }
}

/// Saves into the downloads folder for a plugin holding the `downloads` grant.
async fn save<T: Send>(
   accessor: &Accessor<T, HasSelf<Guest>>,
   name: String,
   bytes: Vec<u8>,
) -> Result<String, String> {
   if !owner(accessor).permissions.allows(Permission::Downloads) {
      return Err("needs the downloads grant (import halo-downloads)".to_owned());
   }
   if accessor.with(|mut access| access.get().blocking) {
      return Err("not from a blocking hook".to_owned());
   }
   let name = save_name(&name).ok_or_else(|| "no file name left".to_owned())?;
   if bytes.len() > SAVE_MOST {
      return Err("more than 256 MiB".to_owned());
   }
   let plugin = owner(accessor);
   let who = plugin.name.clone();
   off_thread(&plugin, move || {
      let dir = crate::halo_files::downloads().ok_or_else(|| "no downloads folder".to_owned())?;
      crate::halo_files::save_unique(&dir, &name, &bytes).map_err(|err| {
         log::warn!("[{who}] save-download: {}", err.kind());
         format!("couldn't save: {}", err.kind())
      })
   })
   .await
   .unwrap_or_else(|| Err("Discord is busy".to_owned()))
}

#[cfg(test)]
mod tests {
   use super::drawn_of;

   #[test]
   fn drawn_messages_give_their_place_and_text() {
      let drawn = drawn_of(
         r#"{"id":"5","channel_id":"7","guild_id":"9","author":{"id":"11"},"content":"hi"}"#,
      )
      .unwrap();
      assert_eq!((drawn.channel, drawn.guild, drawn.author), (7, Some(9), Some(11)));
      assert_eq!(drawn.content, "hi");
      let dm = drawn_of(r#"{"channel_id":7,"content":null}"#).unwrap();
      assert_eq!((dm.guild, dm.author, dm.content.as_str()), (None, None, ""));
      assert!(drawn_of(r#"{"content":"no channel"}"#).is_none());
      assert!(drawn_of("not json").is_none());
   }
}
