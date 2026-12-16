//! Pictures in place of a collapsed server folder's icons. The detour has
//! Discord draw the tile with no servers, which also drops the voice badge,
//! then pushes one image layer. Until a link loads, the layer keeps the image
//! it drew last, or the first server's icon. Where the grid wraps its mask
//! into an element before returning it, the layer goes on in that wrap.

use std::{
   cell::Cell,
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   sync::{
      Arc,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::{
   index::Isa,
   locate::folder_icon::{
      FIELDS,
      FOLDER,
      ID_BYTES,
      IdLayout,
      LAYER_BYTES,
      MASK_SIZES,
      SOURCE_BYTES,
   },
};

use crate::server_list;

/// The tile's mask rounds the picture.
const TILE: u16 = 48;

// Each is over 16 bytes, so every C ABI returns it through a hidden slot as
// Discord does. Linux x86-64 keeps a mask 8 past a 16-byte boundary, so none
// is aligned past 8.
#[repr(C, align(8))]
struct Mask<const N: usize>([u8; N]);

#[repr(C, align(8))]
struct Source([u8; SOURCE_BYTES]);

#[repr(C, align(8))]
struct Layer {
   source: Source,
   fields: [u8; LAYER_BYTES - SOURCE_BYTES],
}

#[repr(C, align(8))]
struct Id([u8; ID_BYTES]);

// `FolderGrid::check` accepts a grid only for buffers of these sizes.
const _: () = assert!(
   size_of::<Mask<{ MASK_SIZES[0] }>>() == MASK_SIZES[0]
      && size_of::<Mask<{ MASK_SIZES[1] }>>() == MASK_SIZES[1]
      && size_of::<Source>() == SOURCE_BYTES
      && size_of::<Layer>() == LAYER_BYTES
      && size_of::<Id>() == ID_BYTES
);

/// Win64 passes the slide in the stack slot after the badge, so it sits
/// there. Hooked plainly, since `crate::hook_sret` would take `cx` in `x7`.
type GridFn<const N: usize> = unsafe extern "C" fn(
   *const u8,
   *const u8,
   *const usize,
   usize,
   *const u8,
   f32,
   usize,
   usize,
   *mut c_void,
) -> Mask<N>;
/// [`GridFn`] where the grid takes the badge's element id as a `&str` before
/// `cx`.
type NamedGridFn<const N: usize> = unsafe extern "C" fn(
   *const u8,
   *const u8,
   *const usize,
   usize,
   *const u8,
   f32,
   usize,
   usize,
   *const u8,
   usize,
   *mut c_void,
) -> Mask<N>;
type LayerFn<const N: usize> = unsafe extern "C" fn(*mut Mask<N>, *mut Layer) -> Mask<N>;
/// `FolderGrid::wrap` with its return slot first, the element it writes
/// there opaque. It moves the mask out of the buffer it is handed.
type WrapFn<const N: usize> =
   unsafe extern "C" fn(*mut c_void, *mut Mask<N>, *const c_void) -> *mut c_void;
type SourceFn = unsafe extern "C" fn(*const u8, usize) -> Source;
type FolderIdFn = unsafe extern "C" fn(*const u8, usize, u64) -> Id;

/// Picture id, folder `ElementId` key and URL, oldest first. A folder shows
/// its latest.
static ICONS: RwLock<Vec<(u64, u64, Arc<str>)>> = RwLock::new(Vec::new());
/// Read before every grid draws.
static ANY: AtomicBool = AtomicBool::new(false);
static HOOKED: OnceLock<Hooked> = OnceLock::new();
/// The [`WrapFn`] behind [`wrap`]'s hook.
static WRAP: OnceLock<usize> = OnceLock::new();

thread_local! {
   /// The picture this thread's grid draws, for the next mask it wraps.
   static PENDING: Cell<Option<(Arc<str>, Layer)>> = const { Cell::new(None) };
}

/// `original` and `layer` are a [`GridFn`] (or [`NamedGridFn`] for
/// [`grid_named`]) and a [`LayerFn`] for the mask size whose detour is hooked.
struct Hooked {
   original:  usize,
   layer:     usize,
   source:    SourceFn,
   folder_id: FolderIdFn,
   id:        IdLayout,
   image:     u16,
   /// Where the layer's fields start past its source.
   gap:       usize,
   /// Whether the grid wraps its mask in [`wrap`] rather than returning it.
   wraps:     bool,
}

/// Runs before `server_list` hooks the entry the locator reads.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::FOLDER_GRID.get(ix).and_then(|found| {
      let id = found.check(Isa::HOST, || Ok(crate::located::SCALE_FADE.get(ix)?.layout))?;
      Ok((found, id))
   });
   let (found, id) = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("folder icons: {err}, no folder pictures");
         return;
      },
   };
   let size = MASK_SIZES.iter().position(|&size| size == found.mask_size);
   if let Some(at) = found.wrap {
      let detour = match size {
         Some(0) => wrap::<{ MASK_SIZES[0] }> as *const () as usize,
         Some(1) => wrap::<{ MASK_SIZES[1] }> as *const () as usize,
         _ => 0,
      };
      // SAFETY: runs before Discord's threads, and `wrap` takes the wrap's
      // arguments with its return slot first, as `hook_sret` hands them.
      let original = (detour != 0)
         .then(|| unsafe { crate::hook_sret::<usize>(image, at, detour, "folder icons") });
      let Some(Some(original)) = original else {
         log::warn!("folder icons: the mask wrap @ {at:#x} is not hooked, no folder pictures");
         return;
      };
      let _ = WRAP.set(original);
   }
   let detour = match (size, found.takes_name) {
      (Some(0), false) => grid::<{ MASK_SIZES[0] }> as *const () as usize,
      (Some(1), false) => grid::<{ MASK_SIZES[1] }> as *const () as usize,
      (Some(0), true) => grid_named::<{ MASK_SIZES[0] }> as *const () as usize,
      (Some(1), true) => grid_named::<{ MASK_SIZES[1] }> as *const () as usize,
      _ => {
         log::warn!(
            "folder icons: no buffer for a {:#x} byte mask",
            found.mask_size
         );
         return;
      },
   };
   // SAFETY: the locator found these with these signatures on this build,
   // and `check` matched the sizes they return by value.
   let (source, folder_id) = unsafe {
      (
         std::mem::transmute::<usize, SourceFn>(found.source),
         std::mem::transmute::<usize, FolderIdFn>(found.folder_id),
      )
   };
   // SAFETY: runs before Discord's threads, and `grid` has the grid's native
   // ABI.
   let Some(original) =
      (unsafe { crate::hook::<usize>(image, found.grid, detour, "folder icons") })
   else {
      return;
   };
   let _ = HOOKED.set(Hooked {
      original,
      layer: found.layer,
      source,
      folder_id,
      id,
      image: found.layout.image,
      gap: found.layout.fields - SOURCE_BYTES,
      wraps: found.wrap.is_some(),
   });
   log::info!("folder icons: hooked the folder grid @ {:#x}", found.grid);
}

/// False when the grid is not hooked.
pub fn set(id: u64, folder: u64, url: &str) -> bool {
   let Some(key) = HOOKED.get().and_then(|hooked| hooked.key(folder)) else {
      return false;
   };
   let mut icons = ICONS.write().unwrap_or_else(PoisonError::into_inner);
   icons.retain(|&(held, ..)| held != id);
   icons.push((id, key, url.into()));
   ANY.store(true, Ordering::Release);
   drop(icons);
   server_list::invalidate();
   true
}

pub fn remove(id: u64) {
   let mut icons = ICONS.write().unwrap_or_else(PoisonError::into_inner);
   let before = icons.len();
   icons.retain(|&(held, ..)| held != id);
   if icons.len() != before {
      ANY.store(!icons.is_empty(), Ordering::Release);
      drop(icons);
      server_list::invalidate();
   }
}

impl Hooked {
   /// The key in folder `folder`'s `ElementId`.
   fn key(&self, folder: u64) -> Option<u64> {
      // SAFETY: `folder_id` builds an `ElementId` named by `FOLDER`, a static,
      // into a slot larger than any `ElementId`.
      let id = unsafe { (self.folder_id)(FOLDER.as_ptr(), FOLDER.len(), folder) };
      let at = &self.id;
      if *id.0.get(at.tag_at)? != at.tag {
         return None;
      }
      let key = id.0.get(at.key_at..at.key_at + 8)?;
      Some(u64::from_ne_bytes(key.try_into().ok()?))
   }

   fn picked(&self, id: *const u8, slide: f32) -> Option<(Arc<str>, Layer)> {
      let at = &self.id;
      // SAFETY: Discord hands the folder's live `ElementId`, inside which the
      // located tag and key sit.
      if unsafe { id.add(at.tag_at).read() } != at.tag {
         return None;
      }
      // SAFETY: as above, the tag naming the variant with the key.
      let key = unsafe { id.add(at.key_at).cast::<u64>().read_unaligned() };
      let url = ICONS
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .iter()
         .rev()
         .find(|&&(_, held, _)| held == key)
         .map(|(.., url)| Arc::clone(url))?;
      Some((url, layer(self.image, self.gap, slide)))
   }
}

/// Discord leaves the `gap` bytes before the fields zero.
fn layer(image: u16, gap: usize, slide: f32) -> Layer {
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "saturates at 0 and u16::MAX like the grid's own rounding"
   )]
   let slide = slide.round() as u16;
   let mut layer = Layer {
      source: Source([0; SOURCE_BYTES]),
      fields: [0; LAYER_BYTES - SOURCE_BYTES],
   };
   // Kind, four corner radii, x and y, width and height.
   let fields: [u16; FIELDS] = [image, 0, 0, 0, 0, 0, slide, TILE, TILE];
   let after = layer.fields.get_mut(gap..).unwrap_or_default();
   for (into, field) in after.as_chunks_mut().0.iter_mut().zip(fields) {
      *into = field.to_ne_bytes();
   }
   layer
}

/// Calls Discord's grid once either way, since nothing located could drop a
/// second mask.
unsafe extern "C" fn grid<const N: usize>(
   id: *const u8,
   color: *const u8,
   guilds: *const usize,
   count: usize,
   badge: *const u8,
   slide: f32,
   a5: usize,
   a6: usize,
   cx: *mut c_void,
) -> Mask<N> {
   // The jump is written just before `HOOKED` is set, all before Discord
   // runs.
   let hooked = HOOKED.wait();
   // SAFETY: `install` hooked this detour for a grid without the name.
   let original = unsafe { std::mem::transmute::<usize, GridFn<N>>(hooked.original) };
   draw(hooked, id, slide, count, |count| {
      // SAFETY: the trampoline runs the grid with Discord's own arguments,
      // the server count aside.
      unsafe { original(id, color, guilds, count, badge, slide, a5, a6, cx) }
   })
}

/// [`grid`] for grids taking the badge's element id.
unsafe extern "C" fn grid_named<const N: usize>(
   id: *const u8,
   color: *const u8,
   guilds: *const usize,
   count: usize,
   badge: *const u8,
   slide: f32,
   a5: usize,
   a6: usize,
   name: *const u8,
   name_len: usize,
   cx: *mut c_void,
) -> Mask<N> {
   let hooked = HOOKED.wait();
   // SAFETY: `install` hooked this detour for a grid taking the name.
   let original = unsafe { std::mem::transmute::<usize, NamedGridFn<N>>(hooked.original) };
   draw(hooked, id, slide, count, |count| {
      // SAFETY: as in `grid`.
      unsafe {
         original(
            id, color, guilds, count, badge, slide, a5, a6, name, name_len, cx,
         )
      }
   })
}

/// Draws the folder through `original` with its servers, or with none and
/// the picked image pushed on top, in [`wrap`] where the grid wraps.
fn draw<const N: usize>(
   hooked: &Hooked,
   id: *const u8,
   slide: f32,
   count: usize,
   original: impl Fn(usize) -> Mask<N>,
) -> Mask<N> {
   let picked = if ANY.load(Ordering::Acquire) && !id.is_null() {
      panic::catch_unwind(AssertUnwindSafe(|| hooked.picked(id, slide)))
         .ok()
         .flatten()
   } else {
      None
   };
   let Some((url, layer)) = picked else {
      return original(count);
   };
   if hooked.wraps {
      // The grid's return is the element, not a mask, so it passes through
      // untouched. The guard drops the picture if the grid wrapped nothing.
      let _drawing = Drawing::new(url, layer);
      return original(0);
   }
   let mut mask = original(0);
   // SAFETY: `mask` is the grid's own, which nothing else holds.
   unsafe { picture(hooked, &raw mut mask, &url, layer) };
   mask
}

/// Holds the picture for [`wrap`] while the grid runs.
struct Drawing;

impl Drawing {
   fn new(url: Arc<str>, layer: Layer) -> Self {
      PENDING.set(Some((url, layer)));
      Self
   }
}

impl Drop for Drawing {
   fn drop(&mut self) {
      PENDING.take();
   }
}

/// Pushes the pending picture onto `mask` before Discord wraps it. Only the
/// grid's own wrap runs while one is pending on this thread, so other masks
/// are left alone.
unsafe extern "C" fn wrap<const N: usize>(
   out: *mut c_void,
   mask: *mut Mask<N>,
   at: *const c_void,
) -> *mut c_void {
   // `install` sets both before hooking the grid, which arms this.
   let original = *WRAP.wait();
   if let Some((url, layer)) = PENDING.take() {
      // SAFETY: Discord hands its mask by reference, for the wrap to move.
      unsafe { picture(HOOKED.wait(), mask, &url, layer) };
   }
   // SAFETY: `install` hooked this detour for this mask size.
   let original = unsafe { std::mem::transmute::<usize, WrapFn<N>>(original) };
   // SAFETY: Discord's own arguments.
   unsafe { original(out, mask, at) }
}

/// Pushes `layer`, showing `url`, onto the mask at `mask` in place.
///
/// # Safety
///
/// `mask` holds a live mask of the located size that nothing reads during
/// the call.
unsafe fn picture<const N: usize>(
   hooked: &Hooked,
   mask: *mut Mask<N>,
   url: &str,
   mut layer: Layer,
) {
   // SAFETY: `install` hooked the instantiation for the located mask size,
   // which `check` accepted.
   let push = unsafe { std::mem::transmute::<usize, LayerFn<N>>(hooked.layer) };
   // SAFETY: `url` is live UTF-8 for the call, and the source copies it.
   layer.source = unsafe { (hooked.source)(url.as_ptr(), url.len()) };
   // SAFETY: the push moves the mask and the layer out of their buffers, and
   // the new mask is written back over the moved one without dropping it.
   unsafe { mask.write(push(mask, &raw mut layer)) };
}

#[cfg(test)]
mod tests {
   use super::*;

   type TestMask = Mask<{ MASK_SIZES[0] }>;

   const TAG: u8 = 5;
   const KEY: u64 = 0x00C0_FFEE;

   thread_local! {
      static PUSHES: Cell<usize> = const { Cell::new(0) };
   }

   unsafe extern "C" fn push(mask: *mut TestMask, _layer: *mut Layer) -> TestMask {
      PUSHES.set(PUSHES.get() + 1);
      // SAFETY: the code under test hands a live mask.
      unsafe { mask.read() }
   }

   unsafe extern "C" fn wrapped(
      out: *mut c_void,
      _mask: *mut TestMask,
      _at: *const c_void,
   ) -> *mut c_void {
      out
   }

   unsafe extern "C" fn source(_url: *const u8, _len: usize) -> Source {
      Source([0; SOURCE_BYTES])
   }

   unsafe extern "C" fn folder_id(_name: *const u8, _len: usize, _folder: u64) -> Id {
      Id([0; ID_BYTES])
   }

   /// A grid that wraps its mask, as 2.0.101321 does, with a picture for
   /// the folder [`id`] names.
   fn hooked() -> &'static Hooked {
      WRAP.get_or_init(|| wrapped as *const () as usize);
      ICONS.write().unwrap_or_else(PoisonError::into_inner).push((
         1,
         KEY,
         "https://example.invalid/folder.svg".into(),
      ));
      ANY.store(true, Ordering::Release);
      HOOKED.get_or_init(|| {
         Hooked {
            original: 0,
            layer: push as *const () as usize,
            source,
            folder_id,
            id: IdLayout {
               tag_at: 0,
               tag:    TAG,
               key_at: 8,
            },
            image: 1,
            gap: 0,
            wraps: true,
         }
      })
   }

   fn id() -> [u8; 16] {
      let mut id = [0; 16];
      id[0] = TAG;
      id[8..].copy_from_slice(&KEY.to_ne_bytes());
      id
   }

   /// Runs Discord's wrap of a mask through the detour, and returns the
   /// layers pushed onto it first.
   fn wrap_one() -> usize {
      let mut mask = Mask([0; MASK_SIZES[0]]);
      let mut element = [0u8; 0x20];
      let before = PUSHES.get();
      // SAFETY: the test's own buffers, and `hooked` installed the fakes.
      unsafe {
         wrap::<{ MASK_SIZES[0] }>(element.as_mut_ptr().cast(), &raw mut mask, std::ptr::null())
      };
      PUSHES.get() - before
   }

   #[test]
   fn a_wrapping_grid_gets_its_picture_before_the_wrap() {
      let hooked = hooked();
      let id = id();
      let asked = Cell::new(usize::MAX);
      let at_wrap = Cell::new(0);
      let before = PUSHES.get();
      let _element = draw(hooked, id.as_ptr(), 0.0, 3, |count| {
         asked.set(count);
         at_wrap.set(wrap_one());
         Mask([0; MASK_SIZES[0]])
      });
      assert_eq!(asked.get(), 0, "the grid draws no servers under a picture");
      assert_eq!(
         at_wrap.get(),
         1,
         "the picture goes on the mask before the wrap"
      );
      assert_eq!(
         PUSHES.get() - before,
         1,
         "the element the grid returns is not written into as a mask"
      );
      assert_eq!(
         wrap_one(),
         0,
         "a later wrap outside the grid gets no picture"
      );
   }

   #[test]
   fn a_grid_that_wraps_nothing_leaves_no_picture_behind() {
      let hooked = hooked();
      let id = id();
      let _element = draw(hooked, id.as_ptr(), 0.0, 3, |_| Mask([0; MASK_SIZES[0]]));
      assert_eq!(wrap_one(), 0);
   }
}
