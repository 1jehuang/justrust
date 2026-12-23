//! Independently specified import contracts. A missing import is a link error,
//! never dynamic lookup, a weak substitute, a dummy object, or a local SDK path.
use std::collections::BTreeMap;

pub(super) type Files = BTreeMap<String, Vec<u8>>;

// The API vocabulary is data, not a list inferred from a customer's undefined
// symbols. See NOTICE and ci/check-darwin-imports.py for provenance and checks.
const IMPORTS: &str = include_str!("imports.txt");
const TARGETS: &str = "[ arm64-macos, x86_64-macos ]";
const INTEL_OBJC: &str = "_objc_msgSend_stret, _objc_msgSendSuper_stret, _objc_msgSendSuper2_stret, _objc_msgSend_fpret, _objc_msgSend_fp2ret, _class_getMethodImplementation_stret";
const FRAMEWORKS: &str = "System/Library/Frameworks";

// Each listed header is either the declared umbrella or a forwarding include
// for a public subset. Don't let __has_include report an unrelated SDK header.
const HEADERS: &[(&str, &str, &str)] = &[
    ("AudioUnit", include_str!("include/AudioUnit.h"), ""),
    ("CoreAudio", include_str!("include/CoreAudio.h"), ""),
    (
        "CoreFoundation",
        include_str!("include/CoreFoundation.h"),
        "CFBase CFDate CFString CFData CFArray CFDictionary CFNumber CFRunLoop",
    ),
    (
        "CoreGraphics",
        include_str!("include/CoreGraphics.h"),
        "CGBase CGGeometry CGAffineTransform CGDirectDisplay CGDisplayConfiguration CGColor CGColorSpace CGImage CGDataProvider CGContext CGBitmapContext CGError",
    ),
    (
        "Security",
        include_str!("include/Security.h"),
        "SecBase SecRandom",
    ),
    (
        "SystemConfiguration",
        include_str!("include/SystemConfiguration.h"),
        "SCNetworkReachability SCDynamicStore SCDynamicStoreCopySpecific SCSchemaDefinitions",
    ),
    (
        "IOKit",
        include_str!("include/IOKit.h"),
        "IOKitLib IOKitKeys IOTypes IOReturn",
    ),
    (
        "Foundation",
        include_str!("include/Foundation.h"),
        "NSString NSArray NSDictionary NSData NSDate NSURL NSError NSProcessInfo NSObjCRuntime NSRange NSValue NSObject",
    ),
];

pub(super) fn files() -> Files {
    let mut files = Files::new();
    for section in IMPORTS.split("\n\n") {
        let (heading, body) = section.split_once('\n').expect("framework imports");
        let name = heading.trim_matches(['[', ']']);
        let (file, install) = if name == "objc" {
            (
                "usr/lib/libobjc.tbd".to_owned(),
                "/usr/lib/libobjc.A.dylib".to_owned(),
            )
        } else if name == "iconv" {
            (
                "usr/lib/libiconv.tbd".to_owned(),
                "/usr/lib/libiconv.2.dylib".to_owned(),
            )
        } else {
            let version = if matches!(name, "AppKit" | "Foundation") {
                "C"
            } else {
                "A"
            };
            let dir = format!("{FRAMEWORKS}/{name}.framework");
            (
                format!("{dir}/{name}.tbd"),
                format!("/{dir}/Versions/{version}/{name}"),
            )
        };
        let symbols = body
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(", _");
        let mut stub = format!(
            "--- !tapi-tbd\ntbd-version: 4\ntargets: {TARGETS}\ninstall-name: '{install}'\nexports:\n  - targets: {TARGETS}\n    symbols: [ _{symbols} ]\n"
        );
        if name == "objc" {
            stub.push_str(&format!(
                "  - targets: [ x86_64-macos ]\n    symbols: [ {INTEL_OBJC} ]\n"
            ));
        }
        stub.push_str("...\n");
        files.insert(file, stub.into_bytes());
    }
    for &(name, contents, aliases) in HEADERS {
        let dir = format!("{FRAMEWORKS}/{name}.framework/Headers");
        files.insert(format!("{dir}/{name}.h"), contents.as_bytes().to_vec());
        for header in aliases.split_ascii_whitespace() {
            files.insert(
                format!("{dir}/{header}.h"),
                format!("#include <{name}/{name}.h>\n").into_bytes(),
            );
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn only_named_verified_symbols_and_headers() {
        let mut libraries = BTreeMap::new();
        for section in IMPORTS.split("\n\n") {
            let (heading, body) = section.split_once('\n').unwrap();
            let name = heading
                .strip_prefix('[')
                .unwrap()
                .strip_suffix(']')
                .unwrap();
            assert!(!name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric()));
            let mut exports = BTreeSet::new();
            for symbol in body.split_ascii_whitespace() {
                assert!(
                    symbol
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
                );
                assert!(exports.insert(symbol), "duplicate {name}: {symbol}");
            }
            assert!(!exports.is_empty());
            assert!(libraries.insert(name, exports).is_none());
        }
        assert!(libraries["CoreFoundation"].contains("__CFConstantStringClassReference"));
        assert!(!libraries["objc"].contains("objc_msgSend_stret"));
        // One declaration per line. Check even declarations the smoke app
        // does not call, including data exports and pointer return types.
        let decl = regex::Regex::new(r"([a-zA-Z_][a-zA-Z0-9_]*)\s*[;(]").unwrap();
        for &(framework, header, _) in HEADERS {
            for line in header
                .lines()
                .filter(|s| s.starts_with("extern ") && !s.contains('"'))
            {
                let symbol = decl.captures(line).unwrap().get(1).unwrap().as_str();
                assert!(
                    libraries[framework].contains(symbol),
                    "{framework}: {symbol}"
                );
            }
        }
    }
}
