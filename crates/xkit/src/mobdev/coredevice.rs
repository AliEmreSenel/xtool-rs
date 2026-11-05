//! Application launch through the iOS 17+ CoreDevice application service.
use super::xpc::Xpc;
use crate::{Error, Result};
use std::io::{Read, Write};

fn dict<const N: usize>(entries: [(&str, Xpc); N]) -> Xpc {
    Xpc::Dict(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}

fn get<'a>(value: &'a Xpc, key: &str) -> Option<&'a Xpc> {
    let Xpc::Dict(entries) = value else {
        return None;
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn error_description(error: &Xpc) -> String {
    fn describe(error: &Xpc, messages: &mut Vec<String>, depth: usize) {
        if depth > 16 {
            return;
        }
        if let Some(info) = get(error, "userInfo") {
            for key in [
                "NSLocalizedDescription",
                "NSLocalizedFailureReason",
                "NSLocalizedRecoverySuggestion",
            ] {
                if let Some(Xpc::String(message)) = get(info, key) {
                    if !messages.contains(message) {
                        messages.push(message.clone());
                    }
                }
            }
            if let Some(underlying) = get(info, "NSUnderlyingError") {
                describe(underlying, messages, depth + 1);
            }
        }
    }
    let mut messages = Vec::new();
    describe(error, &mut messages, 0);
    if messages.is_empty() {
        let domain = match get(error, "domain") {
            Some(Xpc::String(s)) => s.as_str(),
            _ => "CoreDevice",
        };
        let code = match get(error, "code") {
            Some(Xpc::Int64(n)) => n.to_string(),
            _ => "unknown".into(),
        };
        return format!("{domain} error {code}");
    }
    messages.join(" ")
}

fn launch_request(
    bundle_id: &str,
    args: &[String],
    suspended: bool,
    stdio: Option<[u8; 16]>,
) -> Result<Xpc> {
    let empty = || Xpc::Dict(Vec::new());
    let input = dict([
        (
            "applicationSpecifier",
            dict([(
                "bundleIdentifier",
                dict([("_0", Xpc::String(bundle_id.to_owned()))]),
            )]),
        ),
        (
            "options",
            dict([
                (
                    "arguments",
                    Xpc::Array(args.iter().cloned().map(Xpc::String).collect()),
                ),
                (
                    "environmentVariables",
                    if stdio.is_some() {
                        // Apple's development launch mode mirrors os_log/NSLog
                        // into stderr, alongside print/printf. This is also used
                        // by LLDB's DarwinLog plugin when stderr echo is enabled.
                        dict([
                            ("OS_ACTIVITY_DT_MODE", Xpc::String("YES".into())),
                            ("OS_ACTIVITY_MODE", Xpc::String("debug".into())),
                        ])
                    } else {
                        empty()
                    },
                ),
                ("standardIOUsesPseudoterminals", Xpc::Bool(true)),
                ("startStopped", Xpc::Bool(suspended)),
                ("terminateExisting", Xpc::Bool(true)),
                ("user", dict([("shortName", Xpc::String("mobile".into()))])),
                (
                    "platformSpecificOptions",
                    Xpc::Data(crate::plistx::encode_xml(&plist::Value::Dictionary(
                        plist::Dictionary::new(),
                    ))?),
                ),
            ]),
        ),
        (
            "standardIOIdentifiers",
            stdio
                .map(|id| {
                    dict([
                        ("standardOutput", Xpc::Uuid(id)),
                        ("standardError", Xpc::Uuid(id)),
                    ])
                })
                .unwrap_or_else(empty),
        ),
    ]);
    Ok(dict([
        ("CoreDevice.CoreDeviceDDIProtocolVersion", Xpc::Int64(2)),
        (
            "CoreDevice.coreDeviceVersion",
            dict([
                (
                    "components",
                    Xpc::Array(vec![Xpc::UInt64(629), Xpc::UInt64(3)]),
                ),
                ("originalComponentsCount", Xpc::Int64(2)),
                ("stringValue", Xpc::String("629.3".into())),
            ]),
        ),
        (
            "CoreDevice.deviceIdentifier",
            Xpc::String(uuid::Uuid::new_v4().to_string()),
        ),
        (
            "CoreDevice.invocationIdentifier",
            Xpc::String(uuid::Uuid::new_v4().to_string()),
        ),
        (
            "CoreDevice.featureIdentifier",
            Xpc::String("com.apple.coredevice.feature.launchapplication".into()),
        ),
        ("CoreDevice.action", empty()),
        ("CoreDevice.input", input),
    ]))
}

pub fn launch<S: Read + Write>(
    stream: &mut S,
    bundle_id: &str,
    args: &[String],
    suspended: bool,
) -> Result<u32> {
    launch_with_stdio(stream, bundle_id, args, suspended, None)
}

/// Launch with a preopened `com.apple.coredevice.openstdiosocket` UUID.
/// When supplied, attach both outputs and enable development log mirroring.
pub fn launch_with_stdio<S: Read + Write>(
    stream: &mut S,
    bundle_id: &str,
    args: &[String],
    suspended: bool,
    stdio: Option<[u8; 16]>,
) -> Result<u32> {
    let reply =
        super::rsd::remote_request(stream, launch_request(bundle_id, args, suspended, stdio)?)?;
    let output = get(&reply, "CoreDevice.output").ok_or_else(|| {
        Error::msg(format!(
            "CoreDevice launch failed: {}",
            error_description(get(&reply, "CoreDevice.error").unwrap_or(&reply))
        ))
    })?;
    fn pid(value: &Xpc) -> Option<u32> {
        match value {
            Xpc::Dict(entries) => entries.iter().find_map(|(key, value)| {
                if matches!(key.as_str(), "processIdentifier" | "pid") {
                    match value {
                        Xpc::Int64(v) => u32::try_from(*v).ok(),
                        Xpc::UInt64(v) => u32::try_from(*v).ok(),
                        _ => None,
                    }
                } else {
                    pid(value)
                }
            }),
            Xpc::Array(values) => values.iter().find_map(pid),
            _ => None,
        }
    }
    pid(output).ok_or_else(|| {
        Error::msg(format!(
            "CoreDevice launch returned no process identifier: {output:?}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn console_launch_attaches_both_outputs_before_starting_the_process() {
        let id = [0x42; 16];
        let request = launch_request("app", &[], true, Some(id)).unwrap();
        let input = get(&request, "CoreDevice.input").unwrap();
        let stdio = get(input, "standardIOIdentifiers").unwrap();
        assert_eq!(get(stdio, "standardOutput"), Some(&Xpc::Uuid(id)));
        assert_eq!(get(stdio, "standardError"), Some(&Xpc::Uuid(id)));
        assert_eq!(
            get(get(input, "options").unwrap(), "startStopped"),
            Some(&Xpc::Bool(true))
        );
        let environment = get(get(input, "options").unwrap(), "environmentVariables").unwrap();
        assert_eq!(
            get(environment, "OS_ACTIVITY_DT_MODE"),
            Some(&Xpc::String("YES".into()))
        );
        assert_eq!(
            get(environment, "OS_ACTIVITY_MODE"),
            Some(&Xpc::String("debug".into()))
        );
        let request = launch_request("app", &[], false, None).unwrap();
        assert!(
            matches!(get(get(&request,"CoreDevice.input").unwrap(),"standardIOIdentifiers"),Some(Xpc::Dict(v)) if v.is_empty())
        );
        let input = get(&request, "CoreDevice.input").unwrap();
        assert!(
            matches!(get(get(input,"options").unwrap(), "environmentVariables"), Some(Xpc::Dict(v)) if v.is_empty())
        );
    }
}
