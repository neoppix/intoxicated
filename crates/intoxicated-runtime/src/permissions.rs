//! Android permission requests arrive on the app bus before capture starts.
//! INFERRED for live voice. Never grant a feature the host cannot provide.

use serde_json::{json, Value};
use std::ffi::{c_char, c_int, c_void, CStr};

const METHODS: [&str; 5] = [
    "SupportsPermissions",
    "HasPermissions",
    "PermissionsRequest",
    "ShouldShowPermissionUpsell",
    "ShouldShowRequestPermissionRationale",
];

fn response(method: &str, request: &[u8], mic: bool) -> Option<Value> {
    let object = serde_json::from_slice::<Value>(request).ok()?;
    let fields = object.as_object()?;
    if method == "SupportsPermissions" {
        return Some(json!({"permissions": ["MICROPHONE_ACCESS", "LOCAL_NETWORK"]}));
    }
    let names = fields.get("permissions")?.as_array()?;
    if names.is_empty() || !names.iter().all(Value::is_string) {
        return None;
    }
    match method {
        "HasPermissions" | "PermissionsRequest" => {
            let missing: Vec<_> = names
                .iter()
                .filter(|name| match name.as_str() {
                    Some("MICROPHONE_ACCESS") => !mic,
                    Some("LOCAL_NETWORK") => false,
                    _ => true,
                })
                .collect();
            let status = if missing.is_empty() {
                "AUTHORIZED"
            } else {
                "DENIED"
            };
            Some(json!({"status": status, "missingPermissions": missing}))
        }
        "ShouldShowPermissionUpsell" | "ShouldShowRequestPermissionRationale" => {
            Some(json!({"upsellStatus": "HIDE", "hiddenUpsellPermissions": names}))
        }
        _ => None,
    }
}

extern "C" fn answer(
    method: *const c_char,
    request: *const c_char,
    out: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: AsyncHandler passes two terminated strings and a zeroed reply buffer.
    let (method, request, out) = unsafe {
        (
            CStr::from_ptr(method).to_bytes(),
            CStr::from_ptr(request).to_bytes(),
            std::slice::from_raw_parts_mut(out.cast::<u8>(), len),
        )
    };
    let Ok(method) = std::str::from_utf8(method) else {
        return 0;
    };
    let Some(reply) = response(method, request, crate::bionic::microphone_enabled()) else {
        return 0;
    };
    let json = reply.to_string();
    if json.len() >= out.len() {
        return 0;
    }
    out[..json.len()].copy_from_slice(json.as_bytes());
    eprintln!(
        "[permissions] {method} {}",
        reply["status"].as_str().unwrap_or("answered")
    );
    1
}

pub fn arm(symbol: impl Fn(&str) -> Option<*mut c_void>) {
    for method in METHODS {
        if let Err(e) = crate::bus::bind_async(&symbol, "PermissionsProtocol", method, answer) {
            eprintln!("[permissions] {method}: {e}");
            return;
        }
    }
    eprintln!("[permissions] registered Android permission handlers");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_requests_follow_opt_in() {
        let request = br#"{"permissions":["MICROPHONE_ACCESS","LOCAL_NETWORK"]}"#;
        for method in ["HasPermissions", "PermissionsRequest"] {
            assert_eq!(
                response(method, request, true),
                Some(json!({"status":"AUTHORIZED","missingPermissions":[]}))
            );
            assert_eq!(
                response(method, request, false),
                Some(json!({"status":"DENIED","missingPermissions":["MICROPHONE_ACCESS"]}))
            );
            let unsupported = br#"{"permissions":["CAMERA_ACCESS"]}"#;
            assert_eq!(
                response(method, unsupported, true).unwrap()["status"],
                "DENIED"
            );
            for bad in [
                "null",
                "{}",
                "bad",
                r#"{"permissions":[]}"#,
                r#"{"permissions":[42]}"#,
            ] {
                assert!(response(method, bad.as_bytes(), true).is_none());
            }
        }
    }

    #[test]
    fn support_and_prompts_are_separate_from_consent() {
        assert_eq!(
            response(METHODS[0], b"{}", false).unwrap()["permissions"],
            json!(["MICROPHONE_ACCESS", "LOCAL_NETWORK"])
        );
        for method in &METHODS[3..] {
            assert_eq!(
                response(method, br#"{"permissions":["MICROPHONE_ACCESS"]}"#, false),
                Some(
                    json!({"upsellStatus":"HIDE","hiddenUpsellPermissions":["MICROPHONE_ACCESS"]})
                )
            );
        }
    }
}
