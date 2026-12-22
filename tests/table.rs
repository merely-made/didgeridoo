use std::cmp::Ordering;

use didgeridoo::{Lua, Table, Value};

#[test]
fn test_table_iter() {
    let mut lua = Lua::core();

    lua.enter(|ctx| {
        let table = Table::new(&ctx);

        table.set(ctx, 1, "1").unwrap();
        table.set(ctx, 2, "2").unwrap();
        table.set(ctx, 3, "3").unwrap();
        table.set(ctx, "1", 1).unwrap();
        table.set(ctx, "2", 2).unwrap();
        table.set(ctx, "3", 3).unwrap();

        let mut pairs = table.iter().collect::<Vec<_>>();
        pairs.sort_by(|&(ak, _), &(bk, _)| match (ak, bk) {
            (didgeridoo::Value::Integer(a), didgeridoo::Value::Integer(b)) => a.cmp(&b),
            (didgeridoo::Value::Integer(_), didgeridoo::Value::String(_)) => Ordering::Less,
            (didgeridoo::Value::String(_), didgeridoo::Value::Integer(_)) => Ordering::Greater,
            (didgeridoo::Value::String(a), didgeridoo::Value::String(b)) => a.cmp(&b),
            _ => unreachable!(),
        });

        assert_eq!(pairs.len(), 6);
        assert!(matches!(pairs[0], (Value::Integer(1), Value::String(s)) if s == "1" ));
        assert!(matches!(pairs[1], (Value::Integer(2), Value::String(s)) if s == "2" ));
        assert!(matches!(pairs[2], (Value::Integer(3), Value::String(s)) if s == "3" ));
        assert!(matches!(pairs[3], (Value::String(s), Value::Integer(1)) if s == "1" ));
        assert!(matches!(pairs[4], (Value::String(s), Value::Integer(2)) if s == "2" ));
        assert!(matches!(pairs[5], (Value::String(s), Value::Integer(3)) if s == "3" ));

        for (k, _) in table.iter() {
            table.set(ctx, k, Value::Nil).unwrap();
        }

        assert!(table.get_value(ctx, 1).is_nil());
        assert!(table.get_value(ctx, 2).is_nil());
        assert!(table.get_value(ctx, 3).is_nil());
        assert!(table.get_value(ctx, "1").is_nil());
        assert!(table.get_value(ctx, "2").is_nil());
        assert!(table.get_value(ctx, "3").is_nil());
    });
}

/// A table against a plain map, over a long random run of sets, removals and reads. The keys are
/// few enough that they are often removed and set again, and cover the array part, the map part and
/// the boundary between them.
#[test]
fn a_table_agrees_with_a_map() {
    use std::collections::BTreeMap;

    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };

    let mut lua = Lua::core();
    lua.enter(|ctx| {
        for round in 0..40 {
            let table = Table::new(&ctx);
            let mut model = BTreeMap::<(bool, u64), i64>::new();
            // Integer keys, or strings of the same digits, which are garbage collected.
            let key = |(string, n): (bool, u64)| {
                if string {
                    Value::String(ctx.intern(n.to_string().as_bytes()))
                } else {
                    Value::Integer(n as i64)
                }
            };
            let span = 4 << (round % 8);
            for step in 0..2000 {
                let k = (random(3) == 0, random(span));
                let new = (random(5) > 1).then_some(step);
                let old = table
                    .set_raw(&ctx, key(k), new.map_or(Value::Nil, Value::Integer))
                    .unwrap();
                let expected = match new {
                    Some(v) => model.insert(k, v),
                    None => model.remove(&k),
                };
                assert_eq!(old.to_integer(), expected);

                let k = (random(3) == 0, random(span));
                assert_eq!(table.get_raw(key(k)).to_integer(), model.get(&k).copied());
            }

            let mut seen = BTreeMap::new();
            for (k, v) in table.iter() {
                let k = match k {
                    Value::Integer(n) => (false, n as u64),
                    Value::String(s) => (true, s.to_str().unwrap().parse().unwrap()),
                    k => panic!("{k:?} was never set"),
                };
                assert_eq!(seen.insert(k, v.to_integer().unwrap()), None);
                // Clearing a field while iterating is allowed.
                table.set_raw(&ctx, key(k), Value::Nil).unwrap();
            }
            assert_eq!(seen, model);
            assert_eq!(table.length(), 0);
        }
    });
}
