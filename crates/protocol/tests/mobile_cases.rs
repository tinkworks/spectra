//! Replays `contract/cases/protocol-mobile`: capabilities documents and flow reports of a phone,
//! Android and iOS, tethered and from the app. A valid document prints as the bytes it came in as;
//! an invalid one prints its error.

use serde::{Deserialize, Serialize};
use spectra_base::gojson;
use spectra_contract::Layer;
use spectra_protocol::{ProtocolError, code_of, decode_flow_report, decode_spectra_capabilities};

#[derive(Deserialize)]
struct Input {
    kind: String,
    input: String,
}

fn print<T: Serialize>(got: Result<T, ProtocolError>) -> (Vec<u8>, i32) {
    let (mut out, exit) = match got {
        Ok(doc) => (gojson::to_vec(&doc).expect("encode"), 0),
        Err(e) => {
            let text = e.to_string();
            assert!(text.starts_with(&format!("{}: ", code_of(&e))), "{text:?} does not lead with its code");
            (text.into_bytes(), 1)
        }
    };
    out.push(b'\n');
    (out, exit)
}

#[test]
fn protocol_mobile_cases_match() {
    let cases = spectra_contract::cases("protocol-mobile");
    assert_eq!(cases.len(), 16, "protocol-mobile case count");
    let mut failures = Vec::new();
    for case in &cases {
        let input: Input = case.input();
        let (stdout, exit) = match input.kind.as_str() {
            "capabilities" => print(decode_spectra_capabilities(input.input.as_bytes())),
            "flows" => print(decode_flow_report(input.input.as_bytes())),
            other => panic!("unknown kind {other}"),
        };
        if exit == 0 {
            assert_eq!(String::from_utf8_lossy(&stdout).trim_end(), input.input, "{}: re-encoded differently", case.name);
        }
        for (layer, got) in [(Layer::Stdout, stdout), (Layer::Exit, exit.to_string().into_bytes())] {
            if let Err(e) = case.check(layer, &got) {
                failures.push(e);
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
