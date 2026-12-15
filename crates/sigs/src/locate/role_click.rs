//! The role pills in profiles, whose left click plugins can take.
//!
//! A pill's render opens with `name(&mut id, "pb-role", role)` and
//! `id(out, div, &id)` on a new div. The button that takes the role away is
//! built by its own function, under `pb-role-x`, which the pill's reaches
//! through a thunk. It sits in an absolute div, the last one that function
//! makes.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Op,
   },
};

/// The pill's element id. Others start with it, and the remove button's is
/// the only one that goes on with `-x`.
const ID: &[u8] = b"pb-role";
const REMOVE_ID: &[u8] = b"pb-role-x";
/// x86-64 `call rel32`.
const CALL_REL32: u8 = 0xE8;
/// GPUI's `Div`, as each builder moves it.
const DIV: u64 = 0x88;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct RoleClick {
   /// The `call rel32` to `name(out, text, len, role) -> out`.
   pub name:   usize,
   /// The `call rel32` to `id(out, div, &id) -> out` right after it.
   pub id:     usize,
   /// The `call rel32` to `absolute(out, div) -> out` on the remove button's
   /// div.
   pub remove: usize,
}

pub fn role_click(ix: &Index<'_>) -> Found<RoleClick> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err("Windows x86-64 only".to_owned());
   }
   let div_new = super::gpui::gpui(ix)?.div_new;
   let (remover, remove) = remove_div(ix, div_new)?;
   let mut found = Vec::new();
   for (load, _) in loads(ix, ID) {
      let Some(pill) = ix.function(load) else {
         continue;
      };
      let calls = pill.calls_at();
      let at = calls.partition_point(|&(site, _)| site < load);
      let Some(&[(_, before), (name, _), (id, setter)]) =
         at.checked_sub(1).and_then(|at| calls.get(at..at + 3))
      else {
         continue;
      };
      if before == div_new && moves_div(ix, setter) && reaches(ix, &calls, remover) {
         found.push(RoleClick { name, id, remove });
      }
   }
   let found = crate::only(found, "role pill id")?;
   for site in [found.name, found.id, found.remove] {
      if ix.image.read(site, 1) != Some(&[CALL_REL32][..]) {
         return Err(format!("{site:#x} is no near call"));
      }
   }
   Ok(found)
}

/// The function that builds the remove button, and the first builder call on
/// the last `div()` it makes.
fn remove_div(ix: &Index<'_>, div_new: usize) -> Found<(usize, usize)> {
   let mut found = Vec::new();
   for (load, _) in loads(ix, REMOVE_ID) {
      let Some(func) = ix.function(load) else {
         continue;
      };
      let calls = func.calls_at();
      let Some(last) = calls.iter().rposition(|&(_, callee)| callee == div_new) else {
         continue;
      };
      if let Some(&(site, absolute)) = calls.get(last + 1)
         && moves_div(ix, absolute)
      {
         found.push((func.start, site));
      }
   }
   crate::only(found, "role remove button div")
}

/// Whether one of `calls` is to `target`, or to a function that calls it.
fn reaches(ix: &Index<'_>, calls: &[(usize, usize)], target: usize) -> bool {
   calls.iter().any(|&(_, callee)| {
      callee == target || ix.func(callee).is_ok_and(|func| func.calls().contains(&target))
   })
}

/// The sites that load a literal starting with `id`, with the literal.
fn loads(ix: &Index<'_>, id: &[u8]) -> Vec<(usize, usize)> {
   ix.text(id)
      .into_iter()
      .flat_map(|hit| ix.loads_of(hit..hit + 1))
      .collect()
}

fn moves_div(ix: &Index<'_>, callee: usize) -> bool {
   ix.func(callee).is_ok_and(|func| {
      func
         .steps()
         .iter()
         .any(|step| matches!(step.op, Op::Imm { value: DIV, .. }))
   })
}
