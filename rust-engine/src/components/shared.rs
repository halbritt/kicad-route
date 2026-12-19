//! Within one BoardModel, each net has a fixed set of pads, graphics,
//! fills and input copper. Generated tracks and vias can vary across
//! strategies and after rollback. Compare them in traversal order and
//! retain only indices into the caller's own copper.
use super::{Copper, Failure};
use crate::{
    model::{Point, ViaKind},
    shared::{Directory, Slot},
    Engine,
};

#[derive(Default)]
pub(crate) struct Partitions(Directory<Key, Plan>);

#[derive(PartialEq, Eq)]
struct Key {
    net: u32,
    count: usize,
    generated: Vec<Wire>,
}

// IDs determine whether copper is from the input. Every generated ID
// is outside the reserved input set. Contact depends on geometry and
// layer membership, including the distinction between tracks and vias.
#[derive(PartialEq, Eq)]
enum Wire {
    Trace(Point, Point, i64, u8),
    Drill(Point, i64, i64, u8, u8, ViaKind),
}

struct Plan {
    units: u64,
    traversal: Vec<u32>,
}

// Indices are bounded by the size check in slot.
const START: u32 = 1 << 31;

impl Partitions {
    fn slot(&self, engine: &Engine, net: u32, items: &[Copper<'_>]) -> Option<Slot<Plan>> {
        let count = items.len();
        let capacity = engine.work.limits().max_search_entries.min(131_072);
        if !(768..=16_384).contains(&count)
            || count > capacity
            || !engine.jumper_groups.is_empty()
            || (count as u64).pow(2) > engine.work.remaining()
            || items.iter().any(|c| c.primitive_count() != 1)
        {
            return None;
        }
        let mut generated = Vec::new();
        let layer = |name: &str| u8::try_from(engine.layer_index(name)?).ok();
        if engine.copper.has_generated_for_net(net) {
            for t in engine.copper.generated().filter(|t| t.net == net) {
                generated.push(Wire::Trace(t.start, t.end, t.width_nm, layer(&t.layer)?));
            }
            for v in engine.copper.generated_vias().filter(|v| v.net == net) {
                generated.push(Wire::Drill(
                    v.at,
                    v.diameter_nm,
                    v.drill_nm,
                    layer(&v.start_layer)?,
                    layer(&v.end_layer)?,
                    v.kind,
                ));
            }
        }
        let cost = count + 8 * generated.len();
        self.0.slot(
            Key {
                net,
                count,
                generated,
            },
            cost,
            capacity,
        )
    }

    pub(crate) fn groups<'a>(
        &self,
        engine: &Engine,
        net: u32,
        items: Vec<Copper<'a>>,
    ) -> Result<Vec<Vec<Copper<'a>>>, Failure> {
        let input = |a: &str, b: &str| engine.copper.is_input_id(a) && engine.copper.is_input_id(b);
        let work = &engine.work;
        let stack = &engine.layer_names;
        let jumpers = &engine.jumper_groups;
        if let Some(slot) = self.slot(engine, net, &items) {
            let mut built = false;
            let mut failure = None;
            let plan = slot.get_or_init(|| {
                built = true;
                let start = work.used();
                let mut traversal = Vec::with_capacity(items.len());
                let result = super::walk(&items, stack, work, jumpers, input, |i, first| {
                    traversal.push(i as u32 | if first { START } else { 0 });
                });
                // A failed traversal applies only to this arm. Other
                // callers use their own budgets and the ordinary walk.
                if let Err(error) = result {
                    failure = Some(error);
                    return None;
                }
                Some(Plan {
                    traversal,
                    units: work.used() - start,
                })
            });
            if let Some(error) = failure {
                return Err(error);
            }
            if let Some(plan) = plan {
                if !built {
                    // With single primitives and no jumper groups, only
                    // the initial charge can be larger than one. Retain
                    // exact exhaustion and control poll positions.
                    work.charge(items.len() as u64)?;
                    work.charge_each(plan.units - items.len() as u64)?;
                }
                let mut groups = Vec::new();
                for &pos in &plan.traversal {
                    if pos & START != 0 {
                        groups.push(Vec::new());
                    }
                    groups
                        .last_mut()
                        .unwrap()
                        .push(items[(pos & !START) as usize]);
                }
                return Ok(groups);
            }
        }
        super::partition(items, stack, work, jumpers, input)
    }
}
