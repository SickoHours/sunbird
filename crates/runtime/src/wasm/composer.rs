//! `messages.hook-pastes` and `hook-composer-changes`: text pasted into the
//! message box, and its text and selection as it draws, for wasm plugins.

use std::sync::{
   Mutex,
   Weak,
};

use wasmtime::component::Resource;

use crate::{
   ComposerText,
   wasm::{
      Guest,
      bindings::sunbird::plugin::{
         messages,
         types::{
            self,
            Place,
         },
      },
      imports::next_id,
      lock,
      session::Session,
   },
};

/// What a [`ComposerHook`] listens for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
   Paste,
   Change,
}

struct Hook {
   id:      u64,
   kind:    Kind,
   session: Weak<Session>,
   tag:     u32,
}

static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

/// A `messages.composer-hook`, which stops its calls once dropped.
pub struct ComposerHook(u64);

impl Drop for ComposerHook {
   fn drop(&mut self) {
      lock(&HOOKS).retain(|hook| hook.id != self.0);
   }
}

impl Guest {
   pub(crate) fn hook_composer(
      &mut self,
      kind: Kind,
      tag: u32,
   ) -> wasmtime::Result<Resource<ComposerHook>> {
      let id = next_id();
      lock(&HOOKS).push(Hook {
         id,
         kind,
         session: self.session.clone(),
         tag,
      });
      let hook = self.table.push(ComposerHook(id))?;
      if kind == Kind::Change
         && let Some(platform) = crate::platform()
         && let Some(composer) = platform.composer_text()
      {
         let channel = crate::wasm::imports::place_here().channel;
         send(&self.session, tag, &composer, channel);
      }
      Ok(hook)
   }
}

impl messages::HostComposerHook for Guest {
   fn drop(&mut self, hook: Resource<ComposerHook>) -> wasmtime::Result<()> {
      self.table.delete(hook)?;
      Ok(())
   }
}

fn hooks(kind: Kind) -> Vec<(Weak<Session>, u32)> {
   lock(&HOOKS)
      .iter()
      .filter(|hook| hook.kind == kind)
      .map(|hook| (hook.session.clone(), hook.tag))
      .collect()
}

fn any(kind: Kind) -> bool {
   lock(&HOOKS).iter().any(|hook| hook.kind == kind)
}

/// Whether a plugin asks about pastes.
#[must_use]
pub fn pastes() -> bool {
   any(Kind::Paste)
}

/// Whether a plugin watches the message box.
#[must_use]
pub fn watched() -> bool {
   any(Kind::Change)
}

/// What the first plugin to answer pastes in place of `text`.
#[must_use]
pub fn paste(text: &str, channel: Option<u64>) -> Option<String> {
   let place = Place {
      channel,
      guild: None,
   };
   hooks(Kind::Paste).into_iter().find_map(|(session, tag)| {
      let text = text.to_owned();
      session
         .upgrade()?
         .blocking(async move |accessor, exports| {
            match exports.composer.as_ref() {
               Some(handler) => handler.call_on_paste(accessor, tag, text, place).await,
               None => Ok(None),
            }
         })
         .flatten()
   })
}

/// Tells every watching plugin the message box drew as `composer`.
pub fn changed(composer: &ComposerText, channel: Option<u64>) {
   for (session, tag) in hooks(Kind::Change) {
      send(&session, tag, composer, channel);
   }
}

fn send(session: &Weak<Session>, tag: u32, composer: &ComposerText, channel: Option<u64>) {
   let Some(session) = session.upgrade() else {
      return;
   };
   let place = Place {
      channel,
      guild: None,
   };
   let composer = types::ComposerText {
      text:  composer.text.clone(),
      start: u32::try_from(composer.start).unwrap_or(u32::MAX),
      end:   u32::try_from(composer.end).unwrap_or(u32::MAX),
   };
   session.run(Box::new(move |accessor, exports| {
      Box::pin(async move {
         match exports.composer.as_ref() {
            Some(handler) => {
               handler
                  .call_on_composer_change(accessor, tag, composer, place)
                  .await
            },
            None => Ok(()),
         }
      })
   }));
}
