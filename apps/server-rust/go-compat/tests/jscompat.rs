use elysian_go_compat::{is_integer, utf16_len};
use serde_json::{Value, json};

#[test]
fn emits_jscompat_receipts() {
    let fixtures: Vec<Value> =
        serde_json::from_str(include_str!("../../compat/jscompat.json")).unwrap();
    for fixture in fixtures {
        let name = fixture["name"].as_str().unwrap();
        let hex = fixture["hex"].as_str().unwrap();
        let value = match fixture["kind"].as_str().unwrap() {
            "utf16" => {
                assert_eq!(hex.len() % 2, 0);
                let bytes: Vec<_> = (0..hex.len())
                    .step_by(2)
                    .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
                    .collect();
                json!(utf16_len(&bytes))
            }
            "integer" => {
                assert_eq!(hex.len(), 16);
                let bits = u64::from_str_radix(hex, 16).unwrap();
                json!(is_integer(f64::from_bits(bits)))
            }
            other => panic!("unknown fixture kind {other}"),
        };
        assert_eq!(value, fixture["want"], "{name}");
        println!("jscompat-receipt {name} {}", json!({"value": value}));
    }
}
