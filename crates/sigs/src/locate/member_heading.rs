//! The headings of the member list, whose left click plugins can take where
//! they name a role.
//!
//! One function draws a heading, `(id, len, &title, count, ..) -> Rc<Node>`,
//! where the id is a role's in digits, or a word such as `online`. Its callers
//! keep the node, and the list turns it into an element later and elsewhere,
//! so the node itself has to say which role it is for. It has room for that:
//! the `Option<Rc<dyn Any>>` of its press action, which a heading leaves empty.
//! Every node passes through one function on its way to being an element,
//! `(out, node, ..) -> out`, where the mark can be read and taken off again.

use phoenix_hook::pattern::Pattern;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
      Reg,
      Value,
      flow::{
         self,
         Val,
      },
   },
   locate::{
      copies,
      regs_of,
      stack_arity,
   },
};

/// The message that names a heading for screen readers.
const LABEL: &[u8] = b"CHANNEL_MEMBERS_A11Y_LABEL";
/// The element id of the div one of the callers puts a heading in.
const HOST: &[u8] = b"member-group-host-";
/// An `AnyElement`, which the renderer returns.
const ANY_ELEMENT: usize = 0x20;
/// The two counts in front of what an `Rc` holds.
const COUNTS: usize = 0x10;
/// The most steps a function that sets one field takes.
const SETTER_STEPS: usize = 64;
/// The most arguments the detour on the renderer passes on.
pub const RENDER_ARGS: usize = 7;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemberHeading {
   /// The entry of the function that draws a heading.
   pub draw:   usize,
   /// The entry of the function that turns a node into an element, with at
   /// most [`RENDER_ARGS`] arguments.
   pub render: usize,
   /// Where a node keeps its press action, data first and vtable second.
   pub press:  usize,
}

pub fn member_heading(ix: &Index<'_>) -> Found<MemberHeading> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err("Windows x86-64 only".to_owned());
   }
   let hosts = loaders(ix, HOST);
   let mut draws = loaders(ix, LABEL);
   draws.retain(|draw| {
      hosts.iter().any(|&host| {
         ix.func(host)
            .is_ok_and(|host| host.calls().contains(draw))
      })
   });
   let draw = crate::only(draws, "member list heading")?;

   let mut found = Vec::new();
   for (render, size) in renderers(ix) {
      for unique in uniques(ix, draw, size)? {
         found.push((render, unique, size));
      }
   }
   let (render, unique, size) = crate::only(found, "node renderer")?;
   if returned(ix, render)? != ANY_ELEMENT {
      return Err(format!("{render:#x} returns no AnyElement"));
   }
   let args = stack_arity(ix, &ix.func(render)?);
   if args.is_none_or(|args| args > RENDER_ARGS) {
      return Err(format!("{render:#x} takes {args:?} arguments"));
   }

   let mut slots: Vec<usize> = ix
      .func(unique)?
      .callers()
      .iter()
      .filter_map(|setter| action_slot(ix, setter, unique))
      .filter(|slot| slot + 2 * size_of::<u64>() <= size)
      .collect();
   slots.sort_unstable();
   slots.dedup();
   let press = crate::only(slots, "node press action")?;
   Ok(MemberHeading {
      draw,
      render,
      press,
   })
}

/// The functions that turn a described element into a GPUI one, each with the
/// size of the description it takes.
///
/// Their callers open the element's key with `mh@`, then copy the description
/// into the frame and pass that on behind the return slot.
fn renderers(ix: &Index<'_>) -> Vec<(usize, usize)> {
   // mov byte ptr [vec+len+2], '@'; mov word ptr [vec+len], "mh"
   let keyed = Pattern::new("C6 ?? ?? 02 40 66 C7 ?? ?? 6D 68");
   let Some(node) = ix.isa.slot_arg(0) else {
      return Vec::new();
   };
   let mut found = Vec::new();
   for site in ix.image.scan(keyed) {
      let Some(func) = ix.function(site) else {
         continue;
      };
      let steps = func.flat_steps();
      let regs = regs_of(ix, &steps);
      for copy in copies(ix, &steps, &regs) {
         if !matches!(copy.dest, Val::Stack(_)) || steps[copy.step].at < site {
            continue;
         }
         let next = steps
            .iter()
            .zip(&regs)
            .skip(copy.step + 1)
            .find(|(step, _)| flow::calls(step));
         if let Some((step, regs)) = next
            && let Op::Call(callee) = step.op
            && regs[usize::from(node)] == copy.dest
         {
            found.push((callee, copy.len));
         }
      }
   }
   found.sort_unstable();
   found.dedup();
   found
}

/// How many bytes `func` writes through its return slot, which it must fill by
/// itself, front to back and no further.
fn returned(ix: &Index<'_>, func: usize) -> Found<usize> {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      OpKind,
      Register,
   };
   let slot = ix.isa.slot().ok_or("no return slot register")?;
   let args: Vec<_> = (0..4).filter_map(|arg| ix.isa.arg(arg)).collect();
   let mut written = Vec::new();
   let mut handed_on = false;
   flow::follow(ix.isa, &ix.func(func)?.flat_steps(), slot, |step, holds| {
      handed_on |= flow::calls(step) && args.iter().any(|&arg| holds(arg));
      let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
         return;
      };
      // Read again here: `Op` leaves out the vector stores that move it.
      let insn = Decoder::new(64, code, DecoderOptions::NONE).decode();
      let base = insn.memory_base();
      if insn.op0_kind() == OpKind::Memory
         && insn.memory_index() == Register::None
         && base.is_gpr64()
         && Reg::try_from(base.number()).is_ok_and(holds)
      {
         let at = insn.memory_displacement64().cast_signed();
         written.push((at, insn.memory_size().size()));
      }
   });
   written.sort_unstable();
   written.dedup();
   let end = written.iter().try_fold(0, |end, &(at, size)| {
      (usize::try_from(at) == Ok(end)).then_some(end + size)
   });
   match end {
      Some(end) if !handed_on => Ok(end),
      _ => Err(format!("{func:#x} fills its return slot some other way")),
   }
}

/// `Rc::make_mut` for values of `size` bytes, as the setters `draw` calls use
/// it: it tells whether both counts are one, and otherwise boxes a clone.
fn uniques(ix: &Index<'_>, draw: usize, size: usize) -> Found<Vec<usize>> {
   let mut called: Vec<usize> = ix
      .func(draw)?
      .calls()
      .into_iter()
      .filter_map(|setter| ix.func(setter).ok())
      .flat_map(|setter| setter.calls())
      .collect();
   called.sort_unstable();
   called.dedup();
   called.retain(|&callee| {
      let Ok(func) = ix.func(callee) else {
         return false;
      };
      let steps = func.head(SETTER_STEPS);
      let counts_one = |at: isize| {
         steps.iter().any(|step| {
            matches!(step.op, Op::CmpMem { offset, size: 8, value: 1, .. } if offset == at)
         })
      };
      counts_one(0)
         && counts_one(8)
         && func.calls().into_iter().any(|boxed| {
            ix.func(boxed).is_ok_and(|boxed| {
               let steps = boxed.flat_steps();
               copies(ix, &steps, &regs_of(ix, &steps))
                  .iter()
                  .any(|copy| copy.len == size + COUNTS)
            })
         })
   });
   Ok(called)
}

/// The field `setter` fills when it is `(&mut Rc<Node>, Rc<dyn Any>)`: it
/// gets at the node through `unique`, drops what the field held, and stores
/// its second and third argument there, side by side.
fn action_slot(ix: &Index<'_>, setter: &Func<'_>, unique: usize) -> Option<usize> {
   let isa = ix.isa;
   let steps = setter.flat_steps();
   let first = steps.iter().position(flow::calls)?;
   if steps.len() > SETTER_STEPS || steps[first].op != Op::Call(unique) {
      return None;
   }
   // Whether a step's base register holds the node `unique` returned.
   let mut on_node = vec![false; first + 1];
   flow::follow(isa, &steps[first + 1..], isa.ret(), |step, holds| {
      on_node.push(match step.op {
         Op::Store { base, .. } | Op::Offset { base, .. } => holds(base),
         _ => false,
      });
   });
   let stored = |arg: usize| {
      let mut at = Vec::new();
      let mut index = 0;
      flow::follow(isa, &steps, isa.arg(arg)?, |step, holds| {
         if let Op::Store {
            value: Value::Reg(value),
            offset,
            size: 8,
            ..
         } = step.op
            && on_node[index]
            && holds(value)
         {
            at.push(offset);
         }
         index += 1;
      });
      match at[..] {
         [offset] => Some(offset),
         _ => None,
      }
   };
   let data = stored(1)?;
   let drops = steps.iter().zip(&on_node).any(|(step, &on_node)| {
      on_node && matches!(step.op, Op::Offset { offset, .. } if offset == data)
   });
   (drops && stored(2)? == data + 8)
      .then(|| usize::try_from(data).ok())
      .flatten()
}

/// The functions that load a literal starting with `text`.
fn loaders(ix: &Index<'_>, text: &[u8]) -> Vec<usize> {
   let mut found: Vec<usize> = ix
      .text(text)
      .into_iter()
      .flat_map(|hit| ix.loads_of(hit..hit + 1))
      .filter_map(|(site, _)| ix.function(site))
      .map(|func| func.start)
      .collect();
   found.sort_unstable();
   found.dedup();
   found
}
