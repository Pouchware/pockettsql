use pockettsql_types::{SqlType, SqlValue, variant};
use std::cmp::Ordering;
use std::hint::black_box;
use std::time::Instant;

fn encode(value: SqlValue) -> String {
    SqlValue::encode_variant_json(&value.default_type(), &value)
}

#[test]
fn variant_order_is_transitive_across_representations() {
    let values = [
        SqlValue::Guid([0; 16]),
        SqlValue::Binary(vec![1, 0]),
        SqlValue::Binary(vec![1]),
        SqlValue::String("A ".into()),
        SqlValue::String("a".into()),
        SqlValue::Int(-1),
        SqlValue::Bit(false),
        SqlValue::Int(2),
        SqlValue::BigInt(2),
        SqlValue::Decimal(pockettsql_types::SqlDecimal::parse("2.00").unwrap()),
        SqlValue::BigInt(9007199254740992),
        SqlValue::BigInt(9007199254740993),
        SqlValue::Real(-1.0),
        SqlValue::Float(-0.0),
        SqlValue::Real(0.0),
    ]
    .map(encode);
    let ranks = [0, 1, 1, 2, 2, 3, 4, 5, 5, 5, 6, 7, 8, 9, 9];
    for (i, a) in values.iter().enumerate() {
        for (j, b) in values.iter().enumerate() {
            assert_eq!(
                variant::compare(a, b),
                ranks[i].cmp(&ranks[j]),
                "{a} vs {b}"
            );
        }
    }
}

#[test]
#[ignore = "manual release timing comparison"]
fn compare_variant_keys() {
    let data = (0..10000)
        .map(|n| {
            let v = SqlValue::Int(n * 17 % 10000);
            SqlValue::encode_variant_json(&SqlType::Int, &v)
        })
        .collect::<Vec<_>>();
    for cmp in [str::cmp as fn(&str, &str) -> Ordering, variant::compare] {
        let start = Instant::now();
        for _ in 0..100 {
            for pair in data.windows(2) {
                black_box(cmp(black_box(&pair[0]), black_box(&pair[1])));
            }
        }
        println!("{:?}", start.elapsed());
    }
}

#[test]
fn canonical_integers_match_full_variant_decode() {
    let mut values = vec![SqlValue::Bit(false), SqlValue::Bit(true)];
    for n in [
        i64::MIN,
        i64::MAX,
        -9007199254740993,
        9007199254740992,
        9007199254740993,
        -2147483649,
        -2147483648,
        -32769,
        -32768,
        -1,
        0,
        1,
        2,
        255,
        256,
        32767,
        32768,
        2147483647,
        2147483648,
    ] {
        for ty in [
            SqlType::TinyInt,
            SqlType::SmallInt,
            SqlType::Int,
            SqlType::BigInt,
        ] {
            if let Ok(v) = ty.checked_integer(n) {
                values.push(v);
            }
        }
    }
    let keys = values.into_iter().map(encode).collect::<Vec<_>>();
    for a in &keys {
        for b in &keys {
            // Insignificant whitespace forces the general decoder.
            assert_eq!(
                variant::compare(a, b),
                variant::compare(&format!(" {a}"), b),
                "{a} vs {b}"
            );
        }
    }
}
