//! Left clicks on the role pills in profiles, for `ui.hook-role-presses`
//! ([`phoenix_sigs::locate::role_click`]).
//!
//! [`name_detour`] reads the role a pill is for, and [`id_detour`] puts a
//! listener on the pill's div right after. The button that takes the role away
//! sits inside the pill and acts when the mouse goes up, so a press on it must
//! not count: [`remove_detour`] puts a listener on its div too. GPUI captures
//! from the outside in, so the pill clears [`ON_REMOVE`], then the button sets
//! it, and the pill reads it when the press bubbles back up.
//!
//! The member list's role headings take the same press
//! ([`phoenix_sigs::locate::member_heading`]). A heading is drawn as a node,
//! which takes no listener and becomes an element later, so
//! [`heading_detour`] leaves a [`Mark`] with the role in the node's empty
//! press action. [`render_detour`] takes the mark off again before Discord
//! reads the node, and puts the listener on the element.

use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::HashMap,
   ffi::c_void,
   ptr,
   sync::{
      OnceLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::{
   member_heading,
   role_click,
};

use crate::{
   gpui::{
      self,
      RawAnyElement,
      RawDiv,
      RcFnVtbl,
   },
   modal,
};

/// `name(out, text, len, role) -> out`.
type NameFn = unsafe extern "C" fn(usize, usize, usize, u64) -> usize;
/// `id(out, div, &id) -> out`.
type IdFn = unsafe extern "C" fn(*mut RawDiv, usize, usize) -> *mut RawDiv;
/// `absolute(out, div) -> out`.
type AbsoluteFn = unsafe extern "C" fn(*mut RawDiv, usize) -> *mut RawDiv;
/// `heading(id, len, &title, count, ..) -> node`, with eight more on the stack.
type HeadingFn = unsafe extern "C" fn(
   *const u8,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
) -> usize;
/// `render(out, node, ..) -> out`, with at most
/// [`member_heading::RENDER_ARGS`] arguments.
type RenderFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   usize,
   usize,
   usize,
   usize,
   usize,
) -> *mut RawAnyElement;

/// The `MouseButton` byte of `gpui::MouseDownEvent`, as in `double_click`.
const BUTTON: usize = 0x10;
const LEFT: u8 = 2;
/// The most digits a role's id can have.
const MAX_DIGITS: usize = 20;

static NAME: OnceLock<NameFn> = OnceLock::new();
static ID: OnceLock<IdFn> = OnceLock::new();
static ABSOLUTE: OnceLock<AbsoluteFn> = OnceLock::new();
static HEADING: OnceLock<HeadingFn> = OnceLock::new();
static RENDER: OnceLock<RenderFn> = OnceLock::new();
/// Where a node keeps its press action.
static PRESS: OnceLock<usize> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);
static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
   /// The role whose pill the next `id` call names.
   static NEXT: Cell<Option<u64>> = const { Cell::new(None) };
   /// The mark of each role whose heading was drawn. They are never freed, as
   /// a node can outlive any of our own bookkeeping.
   static MARKS: RefCell<HashMap<u64, &'static Mark>> = RefCell::new(HashMap::new());
   /// Whether the press under way is on a remove button.
   static ON_REMOVE: Cell<bool> = const { Cell::new(false) };
}

static PILL_VTBL: RcFnVtbl = listener(pill_press as *const c_void);
static REMOVE_VTBL: RcFnVtbl = listener(remove_press as *const c_void);

/// What an `Rc` of a role points to. [`MARKS`] holds one count of its own, so
/// Discord can clone and drop the `Rc` and never gets to free it.
#[repr(C)]
struct Mark {
   strong: Cell<usize>,
   weak:   Cell<usize>,
   role:   u64,
}

/// The vtable of a `dyn Any`.
#[repr(C)]
struct AnyVtbl {
   drop_in_place: unsafe extern "C" fn(*mut u8),
   size:          usize,
   align:         usize,
   type_id:       unsafe extern "C" fn(*mut [u64; 2], *const u8) -> *mut [u64; 2],
}

/// The vtable of a [`Mark`]'s role, whose address tells our marks from
/// Discord's own press actions.
static MARK_VTBL: AnyVtbl = AnyVtbl {
   drop_in_place: noop_drop,
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   type_id:       mark_type,
};

/// An id no type of Discord's has, should it ask what a mark is.
const MARK_TYPE: [u64; 2] = [0x7375_6e62_6972_6421, 0x726f_6c65_5f6d_6172];

const unsafe extern "C" fn mark_type(out: *mut [u64; 2], _data: *const u8) -> *mut [u64; 2] {
   // SAFETY: the caller passes room for the id.
   unsafe { out.write(MARK_TYPE) };
   out
}

/// A press action, `Option<Rc<dyn Any>>`: no data means none.
#[repr(C)]
struct Press {
   data: *const Mark,
   vtbl: *const AnyVtbl,
}

/// What an `Rc` points to, up to the node it holds.
#[repr(C)]
struct NodeBox {
   strong: usize,
   weak:   usize,
}

/// A zero-sized listener, so GPUI never reads or frees its data.
const fn listener(call: *const c_void) -> RcFnVtbl {
   RcFnVtbl {
      drop_in_place: noop_drop as *const c_void,
      size:          0,
      align:         1,
      call_once:     call,
      call_mut:      call,
      call,
      extra:         ptr::null(),
   }
}

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   install_pills(image, ix);
   install_headings(image, ix);
}

fn install_pills(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("role_click::role_click", || role_click::role_click(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("role click: {err}");
         return;
      },
   };
   // The remove button goes first: without its listener, a press on it would
   // count as one on the pill.
   // SAFETY: runs before Discord's threads, and each detour keeps the ABI of
   // the function it stands in for.
   unsafe {
      let Some(absolute) = crate::hook_call::<AbsoluteFn>(
         image,
         found.remove,
         remove_detour as *const () as usize,
         "role remove button",
      ) else {
         return;
      };
      let _ = ABSOLUTE.set(absolute);
      let Some(id) = crate::hook_call::<IdFn>(
         image,
         found.id,
         id_detour as *const () as usize,
         "role pill div",
      ) else {
         return;
      };
      let _ = ID.set(id);
      let Some(name) = crate::hook_call::<NameFn>(
         image,
         found.name,
         name_detour as *const () as usize,
         "role pill name",
      ) else {
         return;
      };
      let _ = NAME.set(name);
   }
   READY.store(true, Ordering::Release);
   log::info!("role click: hooked the pill at {:#x}", found.name);
}

fn install_headings(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("member_heading::member_heading", || {
      member_heading::member_heading(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("role click: {err}, skipping the member list");
         return;
      },
   };
   let _ = PRESS.set(found.press);
   // The renderer goes first: without it, nothing takes the marks off.
   // SAFETY: as in `install_pills`.
   unsafe {
      let Some(render) = crate::hook::<RenderFn>(
         image,
         found.render,
         render_detour as *const () as usize,
         "node renderer",
      ) else {
         return;
      };
      let _ = RENDER.set(render);
      let Some(heading) = crate::hook::<HeadingFn>(
         image,
         found.draw,
         heading_detour as *const () as usize,
         "member list heading",
      ) else {
         return;
      };
      let _ = HEADING.set(heading);
   }
   // Either hook is enough to take presses: a build whose profile pill is
   // not found still has the member list headings.
   READY.store(true, Ordering::Release);
   log::info!("role click: hooked the member list headings at {:#x}", found.draw);
}

pub fn ready() -> bool {
   READY.load(Ordering::Acquire)
}

pub fn enable(on: bool) {
   ON.store(on, Ordering::Release);
}

fn on() -> bool {
   ON.load(Ordering::Acquire)
}

unsafe extern "C" fn name_detour(out: usize, text: usize, len: usize, role: u64) -> usize {
   NEXT.set((on() && role != 0).then_some(role));
   // SAFETY: forwards to `name` with its arguments.
   unsafe { NAME.wait()(out, text, len, role) }
}

unsafe extern "C" fn id_detour(out: *mut RawDiv, div: usize, id: usize) -> *mut RawDiv {
   // SAFETY: forwards to `id` with its arguments.
   let named = unsafe { ID.wait()(out, div, id) };
   if let Some(role) = NEXT.take() {
      // SAFETY: `out` holds the div `id` just wrote, and only the pointer to
      // its boxed listeners is read, well inside it.
      modal::listen_mouse_down(unsafe { &mut *out }, role as *mut u8, &PILL_VTBL);
   }
   named
}

unsafe extern "C" fn remove_detour(out: *mut RawDiv, div: usize) -> *mut RawDiv {
   // SAFETY: forwards to `absolute` with its arguments.
   let placed = unsafe { ABSOLUTE.wait()(out, div) };
   if on() {
      // SAFETY: as in `id_detour`, for the div `absolute` just wrote.
      modal::listen_mouse_down(unsafe { &mut *out }, ptr::dangling_mut(), &REMOVE_VTBL);
   }
   placed
}

/// The role a heading's id names, if it names one.
///
/// # Safety
///
/// `text` points to `len` readable bytes.
unsafe fn heading_role(text: *const u8, len: usize) -> Option<u64> {
   if text.is_null() || len == 0 || len > MAX_DIGITS {
      return None;
   }
   // SAFETY: forwarded from the caller.
   let digits = unsafe { std::slice::from_raw_parts(text, len) };
   if !digits.iter().all(u8::is_ascii_digit) {
      return None;
   }
   std::str::from_utf8(digits)
      .ok()?
      .parse()
      .ok()
      .filter(|&role| role != 0)
}

unsafe extern "C" fn heading_detour(
   text: *const u8,
   len: usize,
   title: usize,
   count: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
   s4: usize,
   s5: usize,
   s6: usize,
   s7: usize,
) -> usize {
   // SAFETY: the heading's id is a live string, which `heading` reads too.
   let role = on().then(|| unsafe { heading_role(text, len) }).flatten();
   // SAFETY: forwards to `heading` with its arguments.
   let node = unsafe { HEADING.wait()(text, len, title, count, s0, s1, s2, s3, s4, s5, s6, s7) };
   if let Some(role) = role {
      // SAFETY: `heading` just made the node, and the locator found where its
      // press action is.
      unsafe { mark(node as *mut NodeBox, *PRESS.wait(), role) };
   }
   node
}

/// Marks the node in `node` as the heading of `role`, unless something else
/// holds the node too or it has a press action already.
///
/// # Safety
///
/// `node` points to a live `Rc`'s counts, with a node behind them that keeps
/// an `Option<Rc<dyn Any>>` at `press`.
unsafe fn mark(node: *mut NodeBox, press: usize, role: u64) -> bool {
   if node.is_null() {
      return false;
   }
   // SAFETY: forwarded from the caller. With both counts at one, the node is
   // only this heading's.
   unsafe {
      if (*node).strong != 1 || (*node).weak != 1 {
         return false;
      }
      let press = node.add(1).byte_add(press).cast::<Press>();
      if !(*press).data.is_null() {
         return false;
      }
      let mark = mark_of(role);
      mark.strong.set(mark.strong.get() + 1);
      press.write(Press {
         data: mark,
         vtbl: &raw const MARK_VTBL,
      });
   }
   true
}

/// The mark of `role`, made the first time.
fn mark_of(role: u64) -> &'static Mark {
   MARKS.with_borrow_mut(|marks| {
      *marks.entry(role).or_insert_with(|| {
         Box::leak(Box::new(Mark {
            strong: Cell::new(1),
            weak: Cell::new(1),
            role,
         }))
      })
   })
}

/// Takes the mark off `node`, and returns the role it was for.
///
/// # Safety
///
/// `node` points to a live node that keeps an `Option<Rc<dyn Any>>` at `press`.
unsafe fn unmark(node: *mut c_void, press: usize) -> Option<u64> {
   // SAFETY: forwarded from the caller. Only our own marks have our vtable,
   // and those are never freed.
   unsafe {
      let press = node.byte_add(press).cast::<Press>();
      let Press { data, vtbl } = press.read();
      if data.is_null() || !ptr::eq(vtbl, &raw const MARK_VTBL) {
         return None;
      }
      (*press).data = ptr::null();
      let mark = &*data;
      mark.strong.set(mark.strong.get() - 1);
      Some(mark.role)
   }
}

unsafe extern "C" fn render_detour(
   out: *mut RawAnyElement,
   node: *mut c_void,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
) -> *mut RawAnyElement {
   // SAFETY: `render` is about to take the live node.
   let role = unsafe { unmark(node, *PRESS.wait()) };
   // SAFETY: forwards to `render` with its arguments.
   let made = unsafe { RENDER.wait()(out, node, a2, a3, s0, s1, s2) };
   if let Some(role) = role.filter(|_| on()) {
      wrap_row(out, role);
   }
   made
}

/// Puts the heading in `slot` in a div that listens for presses on `role`, as
/// `double_click::wrap_row` does for messages: a node takes no listener.
fn wrap_row(slot: *mut RawAnyElement, role: u64) {
   let Some(mut div) = gpui::v_stack(0.0) else {
      return;
   };
   // SAFETY: `slot` holds the element `render` just wrote, and gets it back or
   // the div around it.
   let mut row = unsafe { ptr::read(slot) };
   if !gpui::push_any(&mut div, &mut row) {
      // SAFETY: the row was not moved into the div.
      unsafe { ptr::write(slot, row) };
      return;
   }
   modal::listen_mouse_down(&mut div, role as *mut u8, &PILL_VTBL);
   gpui::write_any(div, slot);
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
/// `data` is the role's id. Headings hold no remove button, so it serves them
/// as it is.
unsafe fn pill_press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if !on() || !modal::hovered(hitbox, window) {
         return;
      }
      if phase == modal::PHASE_CAPTURE {
         ON_REMOVE.set(false);
         return;
      }
      // SAFETY: GPUI passes the live `MouseDownEvent`.
      if ON_REMOVE.get() || unsafe { event.add(BUTTON).read() } != LEFT {
         return;
      }
      phoenix_runtime::wasm_role_press(data as u64);
      // SAFETY: `app` is the live `&mut App` GPUI handed this listener.
      unsafe { modal::stop_propagation(app) };
   });
}

/// As [`pill_press`], for the button that takes the role away.
unsafe fn remove_press(
   _data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == modal::PHASE_CAPTURE && modal::hovered(hitbox, window) {
         ON_REMOVE.set(true);
      }
   });
}

#[cfg(test)]
mod tests {
   use super::*;

   /// Where the test node keeps its press action.
   const PRESS_AT: usize = 0x18;

   #[repr(C)]
   struct Node {
      counts: NodeBox,
      before: [u64; 3],
      press:  Press,
      after:  u64,
   }

   fn node() -> Node {
      Node {
         counts: NodeBox { strong: 1, weak: 1 },
         before: [7; 3],
         // No action leaves whatever was there before as its vtable.
         press:  Press {
            data: ptr::null(),
            vtbl: &raw const MARK_VTBL,
         },
         after:  7,
      }
   }

   fn put(node: &mut Node, role: u64) -> bool {
      // SAFETY: `Node` is laid out as `mark` wants it.
      unsafe { mark(ptr::from_mut(node).cast(), PRESS_AT, role) }
   }

   fn take(node: &mut Node) -> Option<u64> {
      // SAFETY: as in `put`, past the counts.
      unsafe { unmark(ptr::from_mut(node).cast::<NodeBox>().add(1).cast(), PRESS_AT) }
   }

   fn role_in(text: &str) -> Option<u64> {
      // SAFETY: a live string.
      unsafe { heading_role(text.as_ptr(), text.len()) }
   }

   #[test]
   fn only_a_role_id_names_a_role() {
      assert_eq!(role_in("1047282650123456789"), Some(1_047_282_650_123_456_789));
      for text in [
         "",
         "0",
         "online",
         "12a",
         "-1",
         "+1",
         "99999999999999999999",
         "000000000000000000001",
      ] {
         assert_eq!(role_in(text), None, "{text}");
      }
      // SAFETY: a null string is never read.
      assert_eq!(unsafe { heading_role(ptr::null(), 4) }, None);
   }

   #[test]
   fn a_mark_comes_off_once() {
      let mut node = node();
      assert_eq!(take(&mut node), None);
      assert!(put(&mut node, 11));
      assert_eq!(mark_of(11).strong.get(), 2);
      assert_eq!(take(&mut node), Some(11));
      assert!(node.press.data.is_null());
      assert_eq!(take(&mut node), None);
      assert_eq!(mark_of(11).strong.get(), 1);
      assert_eq!((node.before, node.after), ([7; 3], 7));
   }

   #[test]
   fn a_cloned_node_keeps_its_mark() {
      let mut first = node();
      assert!(put(&mut first, 12));
      // What `Rc::clone` does.
      let mut second = node();
      let mark = mark_of(12);
      mark.strong.set(mark.strong.get() + 1);
      second.press.data = first.press.data;
      assert_eq!(take(&mut first), Some(12));
      assert_eq!(take(&mut second), Some(12));
      assert_eq!(mark.strong.get(), 1);
   }

   #[test]
   fn a_shared_node_gets_no_mark() {
      let mut shared = node();
      shared.counts.strong = 2;
      assert!(!put(&mut shared, 13));
      shared.counts = NodeBox { strong: 1, weak: 2 };
      assert!(!put(&mut shared, 13));
      assert!(shared.press.data.is_null());
   }

   #[test]
   fn discords_own_action_stays() {
      static OTHER: AnyVtbl = AnyVtbl {
         drop_in_place: noop_drop,
         size:          1,
         align:         1,
         type_id:       mark_type,
      };
      let action = Mark {
         strong: Cell::new(1),
         weak:   Cell::new(1),
         role:   0,
      };
      let mut node = node();
      node.press = Press {
         data: &raw const action,
         vtbl: &raw const OTHER,
      };
      assert!(!put(&mut node, 14));
      assert_eq!(take(&mut node), None);
      assert!(ptr::eq(node.press.data, &raw const action));
      assert_eq!(action.strong.get(), 1);
   }
}
