//! Edits run while the active window renders the selected channel's message
//! box.

use std::{
   cell::Cell,
   ffi::c_void,
   ptr,
   sync::{
      Arc,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicU64,
         Ordering,
      },
      mpsc,
   },
   thread::{
      self,
      ThreadId,
   },
   time::Duration,
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   ComposerText,
   Platform,
   UiRefusal,
};
use phoenix_sigs::locate::gpui::composer_input::{
   self,
   ComposerInput,
   Insert,
};

use crate::{
   Desktop,
   gpui::RawAnyElement,
   located,
};

thread_local! {
   pub(super) static FIELD_DRAWN: Cell<bool> = const { Cell::new(false) };
   /// Whether this thread is inside the message box's own render.
   static IN_FIELD: Cell<bool> = const { Cell::new(false) };
   /// Whether the bar drew its suggestion list, which takes Enter.
   #[cfg(any(x86_desktop, target_os = "macos"))]
   pub(super) static LIST_DRAWN: Cell<bool> = const { Cell::new(false) };
}

/// The message box render's arguments match the button row's: pane, channel,
/// one more, Window and Context, with the element returned through its slot.
type RenderFn = unsafe extern "C" fn(usize, usize, usize, usize, usize) -> RawAnyElement;

static INPUT: OnceLock<ComposerInput> = OnceLock::new();
static ORIG_FIELD: OnceLock<RenderFn> = OnceLock::new();
/// Where the editor's state keeps its text and selection.
static TEXT: OnceLock<composer_input::ComposerText> = OnceLock::new();
/// The text and selection of the message box drawn last, with its channel.
static SEEN: Mutex<Option<(u64, ComposerText)>> = Mutex::new(None);
/// Longer text than this is not read: Discord's limit is 4,000 characters.
const MAX_TEXT: usize = 1 << 20;
static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();
static PENDING: Mutex<Vec<Edit>> = Mutex::new(Vec::new());
/// The channel whose message box the active window drew last, 0 before one
/// is drawn. Linux and macOS read the store without its WAL, where the
/// `selected` row lags until Phoenix checkpoints.
static DRAWN: AtomicU64 = AtomicU64::new(0);

struct Edit {
   channel: u64,
   text:    Arc<String>,
   done:    mpsc::Sender<()>,
}

pub(super) fn install(image: &Image<'static>, ix: &located::LazyIndex<'_>) {
   match located::COMPOSER_TEXT.get(ix) {
      Ok(text) => {
         let _ = TEXT.set(text);
      },
      Err(err) => log::warn!("composer text: {err}"),
   }
   #[cfg(windows)]
   phoenix_ui_desktop::set_paste_handler(paste);
   let input = match located::COMPOSER_INPUT.get(ix) {
      Ok(input) => input,
      Err(err) => {
         log::warn!("composer insertion: {err}");
         return;
      },
   };
   if let Some(field) = input.field {
      // SAFETY: runs from `prepare` before Discord's threads, and the
      // locator checked the render's Window and Context slots.
      let Some(orig) = (unsafe {
         crate::hook::<RenderFn>(
            image,
            field,
            field_detour as *const () as usize,
            "composer insertion: message box hook failed",
         )
      }) else {
         return;
      };
      let _ = ORIG_FIELD.set(orig);
   }
   let _ = INPUT.set(input);
}

/// Whether the message box is drawn inside its own render, which the button
/// row's render then leaves to [`field_detour`].
pub(super) fn in_field() -> bool {
   IN_FIELD.get()
}

/// Whether the button row's render draws the message box with its channel.
pub(super) fn bar_draws_field() -> bool {
   INPUT.get().is_some_and(|input| input.field.is_none())
}

unsafe extern "C" fn field_detour(
   a0: usize,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
) -> RawAnyElement {
   let orig = *ORIG_FIELD
      .get()
      .expect("the detour only runs once ORIG_FIELD is set");
   let in_field = IN_FIELD.replace(true);
   let previous_field = FIELD_DRAWN.replace(false);
   #[cfg(any(x86_desktop, target_os = "macos"))]
   let previous_list = LIST_DRAWN.replace(false);
   // SAFETY: forwards every argument to the render.
   let out = unsafe { orig(a0, a1, a2, a3, a4) };
   IN_FIELD.set(in_field);
   if FIELD_DRAWN.replace(previous_field) {
      // SAFETY: the render has released its child borrows. Its pane,
      // Window and Context stay live until this detour returns.
      unsafe { apply(a0, a1, a3, a4) };
   }
   #[cfg(any(x86_desktop, target_os = "macos"))]
   LIST_DRAWN.set(previous_list);
   out
}

/// Asks the paste hooks about text about to be pasted into the message box,
/// and whether to keep Discord from pasting it. The plugins are asked off the
/// UI thread, which then inserts what they answered, or the text itself.
#[cfg(windows)]
fn paste() -> bool {
   if !crate::ctrl_enter::message_box_focused() || !phoenix_runtime::wasm_hooks_pastes() {
      return false;
   }
   let Some(channel) = drawn_channel() else {
      return false;
   };
   let Some(text) = phoenix_ui_desktop::clipboard_text() else {
      return false;
   };
   let _ = thread::Builder::new()
      .name("sunbird-paste".to_owned())
      .spawn(move || {
         let pasted = phoenix_runtime::wasm_paste(&text, Some(channel)).unwrap_or(text);
         if !pasted.is_empty() {
            queue(channel, &pasted);
         }
      });
   true
}

/// The selected channel's message box text and selection, as it last drew.
pub fn text() -> Option<ComposerText> {
   let drawn = drawn_channel()?;
   SEEN.lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .filter(|(channel, _)| *channel == drawn)
      .map(|(_, text)| text.clone())
}

/// Reads the text and selection out of a message box editor's state.
///
/// # Safety
///
/// `state` is a live, unleased `RichTextState` on GPUI's thread.
unsafe fn read(state: *const u8, at: composer_input::ComposerText) -> Option<ComposerText> {
   // SAFETY: as this function's; the locator found these fields read by
   // `insert_text` on the same state.
   let (bytes, len, start, end) = unsafe {
      (
         state.add(at.text).cast::<*const u8>().read_unaligned(),
         state.add(at.text + 8).cast::<usize>().read_unaligned(),
         state.add(at.selection).cast::<usize>().read_unaligned(),
         state
            .add(at.selection + 8)
            .cast::<usize>()
            .read_unaligned(),
      )
   };
   // A capacity read in place of the pointer is small, so a low address is
   // refused rather than dereferenced.
   if len > MAX_TEXT || (len > 0 && bytes.addr() < 0x10000) {
      return None;
   }
   let text = if len == 0 {
      ""
   } else {
      // SAFETY: the state owns `len` initialized bytes at `bytes`.
      std::str::from_utf8(unsafe { std::slice::from_raw_parts(bytes, len) }).ok()?
   };
   let (start, end) = clamped(text, start, end);
   Some(ComposerText {
      text: text.to_owned(),
      start,
      end,
   })
}

/// `start` and `end` moved onto char boundaries, the smaller first, inside
/// `text`.
fn clamped(text: &str, start: usize, end: usize) -> (usize, usize) {
   let snap = |at: usize| {
      let mut at = at.min(text.len());
      while !text.is_char_boundary(at) {
         at -= 1;
      }
      at
   };
   let (start, end) = (snap(start), snap(end));
   (start.min(end), start.max(end))
}

/// Notes what the message box holds, and tells the plugins watching it when
/// that changed.
///
/// # Safety
///
/// As [`read`].
unsafe fn note(channel: u64, state: *const u8, at: composer_input::ComposerText) {
   // SAFETY: as this function's.
   let Some(now) = (unsafe { read(state, at) }) else {
      return;
   };
   let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
   if seen
      .as_ref()
      .is_some_and(|(known, text)| *known == channel && *text == now)
   {
      return;
   }
   *seen = Some((channel, now.clone()));
   drop(seen);
   if phoenix_runtime::wasm_watches_composer() {
      phoenix_runtime::wasm_composer_changed(&now, Some(channel));
   }
}

pub fn insert(desktop: &Desktop, text: &str) -> Result<(), UiRefusal> {
   INPUT.get().ok_or(UiRefusal::NotFoundInThisBuild)?;
   if UI_THREAD
      .get()
      .is_none_or(|id| *id == thread::current().id())
   {
      return Err(UiRefusal::Failed);
   }
   let channel = desktop
      .here()
      .channel
      .and_then(|id| id.parse().ok())
      .ok_or(UiRefusal::Failed)?;
   request(
      channel,
      text,
      Duration::from_secs(1),
      super::buttons::invalidate_composers,
   )
}

pub fn located() -> bool {
   INPUT.get().is_some()
}

/// Inserts `text` into `channel`'s message box when it next draws, for
/// GPUI's own thread, which [`insert`] refuses since it waits on that draw.
pub fn queue(channel: u64, text: &str) {
   let (done, _) = mpsc::channel();
   PENDING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .push(Edit {
         channel,
         text: Arc::new(text.to_owned()),
         done,
      });
   super::buttons::invalidate_composers();
}

/// [`DRAWN`], once a message box was drawn.
pub fn drawn_channel() -> Option<u64> {
   Some(DRAWN.load(Ordering::Relaxed)).filter(|&channel| channel != 0)
}

fn request(
   channel: u64,
   text: &str,
   timeout: Duration,
   redraw: impl FnOnce(),
) -> Result<(), UiRefusal> {
   let (done, reply) = mpsc::channel();
   let text = Arc::new(text.to_owned());
   PENDING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .push(Edit {
         channel,
         text: Arc::clone(&text),
         done,
      });
   redraw();
   if reply.recv_timeout(timeout).is_ok() {
      return Ok(());
   }
   let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(index) = pending
      .iter()
      .position(|edit| Arc::ptr_eq(&edit.text, &text))
   {
      pending.remove(index);
      return Err(UiRefusal::Failed);
   }
   // The render already claimed this edit. Report its actual outcome, so
   // retrying a timeout can never insert the same text twice.
   drop(pending);
   reply.recv().map_err(|_| UiRefusal::Failed)
}

/// The host borrows its String and synchronously copies the selected bytes.
#[repr(C)]
struct BorrowedString {
   capacity: usize,
   bytes:    *const u8,
   len:      usize,
}

type BorrowedInsert = unsafe extern "C" fn(*const u8, *mut c_void, *const BorrowedString);

/// The `&mut dyn FnMut` GPUI's entity update calls with the leased state:
/// the `&str` to insert, which the callback takes, the entity, and the flag
/// it sets once it ran.
#[repr(C)]
struct InsertClosure {
   text:   *mut [usize; 2],
   entity: *const u8,
   ran:    *mut bool,
}

type Update = unsafe extern "C" fn(
   *mut c_void,
   *const u8,
   *const u8,
   usize,
   *mut InsertClosure,
   *const c_void,
);

/// Inserts `text` into the editor `entity` the way the located `insert` does.
///
/// # Safety
///
/// `entity` and `app` are live, on GPUI's thread, with no lease on the
/// entity held.
unsafe fn insert_text(insert: Insert, entity: *const u8, app: *mut c_void, text: &str) -> bool {
   match insert {
      Insert::Borrowed(insert) => {
         let string = BorrowedString {
            capacity: text.len(),
            bytes:    text.as_ptr(),
            len:      text.len(),
         };
         // SAFETY: the located helper borrows the buffer for this call,
         // updates the editor through GPUI and drops its own Context before
         // returning.
         unsafe {
            std::mem::transmute::<usize, BorrowedInsert>(insert)(entity, app, &raw const string);
         }
         true
      },
      Insert::Update {
         update,
         name,
         name_len,
         vtable,
      } => {
         let mut words = [text.as_ptr() as usize, text.len()];
         let mut ran = false;
         let mut closure = InsertClosure {
            text: &raw mut words,
            entity,
            ran: &raw mut ran,
         };
         // SAFETY: the locator checked that the callback behind `vtable`
         // only inserts the closure's `&str`, clones the entity and sets the
         // flag. `name` is the state's type name the update reports panics
         // with.
         unsafe {
            std::mem::transmute::<usize, Update>(update)(
               app,
               entity,
               ptr::with_exposed_provenance(name),
               name_len,
               &raw mut closure,
               ptr::with_exposed_provenance(vtable),
            );
         }
         ran
      },
   }
}

/// # Safety
///
/// Called after the message box was drawn, with this render's pane, channel,
/// Window and Context still live on GPUI's thread.
pub(super) unsafe fn apply(pane: usize, channel: usize, window: usize, cx: usize) {
   let Some(input) = INPUT.get() else { return };
   UI_THREAD.get_or_init(|| thread::current().id());
   let window = ptr::with_exposed_provenance::<*const usize>(window);
   // SAFETY: the located Rc is owned by the live Window. Its two reference
   // counts precede the activation byte, read on the only thread that sets it.
   let active = unsafe {
      let cell = window.byte_add(input.active).read();
      cell.add(2).cast::<u8>().read()
   };
   if active != 1 {
      return;
   }
   DRAWN.store(channel as u64, Ordering::Relaxed);
   let pane = ptr::with_exposed_provenance::<u8>(pane);
   #[cfg(any(x86_desktop, target_os = "macos"))]
   crate::ctrl_enter::message_box_drawn(
      // SAFETY: the pane owns its editor `Entity`, which opens with its id.
      unsafe { pane.add(input.editor).cast::<u64>().read_unaligned() },
      LIST_DRAWN.get(),
   );
   if let Some(&at) = TEXT.get() {
      // SAFETY: the pane owns its editor `Entity`, which opens with its id,
      // and the Context still borrows the App that maps it. Its render has
      // returned, so the state is not leased.
      unsafe {
         let id = pane.add(input.editor).cast::<u64>().read_unaligned();
         let app = ptr::with_exposed_provenance::<*mut c_void>(cx).read();
         let state = crate::modal::entity_state(app, id);
         if !state.is_null() && state.addr() != 1 {
            note(channel as u64, state.cast::<u8>(), at);
         }
      }
   }
   let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
   if !pending.iter().any(|edit| edit.channel == channel as u64) {
      return;
   }
   let cx = ptr::with_exposed_provenance::<*mut c_void>(cx);
   let edits: Vec<_> = pending
      .extract_if(.., |edit| edit.channel == channel as u64)
      .collect();
   drop(pending);
   // SAFETY: the pane owns this editor entity. Its render has returned and
   // released its child leases. The Context still borrows the App.
   let (editor, app) = unsafe { (pane.add(input.editor), cx.read()) };
   for edit in edits {
      // SAFETY: as above, on GPUI's thread.
      if unsafe { insert_text(input.insert, editor, app, &edit.text) } {
         let _ = edit.done.send(());
      }
   }
}

#[cfg(test)]
mod tests {
   use super::clamped;

   #[test]
   fn clamped_moves_offsets_onto_char_boundaries() {
      let text = "aéb";
      assert_eq!(clamped(text, 0, 3), (0, 3));
      assert_eq!(clamped(text, 2, 2), (1, 1));
      assert_eq!(clamped(text, 1, 4), (1, 4));
      assert_eq!(clamped(text, 9, 2), (1, 4));
   }

   #[test]
   fn clamped_puts_the_smaller_offset_first() {
      assert_eq!(clamped("hello", 4, 1), (1, 4));
      assert_eq!(clamped("", 0, 0), (0, 0));
      assert_eq!(clamped("", 5, 7), (0, 0));
   }
}
