use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    input: String,
    #[serde(default)]
    input_hex: String,
    #[serde(default)]
    padding: usize,
    expected: Value,
}

#[test]
fn frozen_go_worker_receipts() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("../../compat/worker.json")).unwrap();
    for case in cases {
        let mut input = if case.input_hex.is_empty() {
            case.input.into_bytes()
        } else {
            case.input_hex
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        };
        if case.padding != 0 {
            let newline = input.iter().position(|byte| *byte == b'\n').unwrap();
            input.splice(newline..newline, std::iter::repeat_n(b' ', case.padding));
        }
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let code = elysian_agent_worker::run(input.as_slice(), &mut output, &mut diagnostics);
        let receipt = json!({"exitCode":code,"stdout":String::from_utf8(output).unwrap(),"stderr":String::from_utf8(diagnostics).unwrap()});
        println!("worker-receipt {} {}", case.name, receipt);
        assert_eq!(receipt, case.expected, "{}", case.name);
    }
}
