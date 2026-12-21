//! DXE Core SBOM generation from the resolved Cargo metadata graph.
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use proc_macro2::{Literal, Span, TokenStream};
use quote::quote;
use serde::Deserialize;
use serde_json::{Value, json};
use syn::{ext::IdentExt, parse::Parser};

const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

#[derive(Default)]
struct SbomOptions {
    oem: Option<String>,
}

impl SbomOptions {
    fn parse(args: TokenStream) -> syn::Result<Self> {
        let mut options = Self::default();
        syn::meta::parser(|meta| {
            if meta.path.is_ident("Oem") {
                if options.oem.is_some() {
                    return Err(meta.error("duplicate `Oem` option"));
                }
                let input = meta.value()?;
                options.oem = Some(if input.peek(syn::LitStr) {
                    let literal = input.parse::<syn::LitStr>()?;
                    let name = literal.value();
                    if name.trim().is_empty() {
                        return Err(syn::Error::new_spanned(literal, "`Oem` must not be blank"));
                    }
                    name
                } else {
                    input.parse::<syn::Ident>()?.unraw().to_string()
                });
                Ok(())
            } else {
                Err(meta.error("unknown SBOM option; expected `Oem`"))
            }
        })
        .parse2(args)?;
        Ok(options)
    }
}

#[derive(Deserialize)]
struct Workspace {
    packages: Vec<Member>,
}

#[derive(Deserialize)]
struct Member {
    manifest_path: PathBuf,
    features: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct Metadata {
    version: u32,
    packages: Vec<Package>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct Resolve {
    root: String,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    features: Vec<String>,
    deps: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    pkg: String,
    dep_kinds: Vec<DependencyKind>,
}

#[derive(Deserialize)]
struct DependencyKind {
    // Cargo represents a normal dependency with a null kind.
    kind: Option<String>,
}

struct Build {
    binary: String,
    target: String,
    rustc: String,
}

struct Revision {
    commit: String,
    dirty: bool,
    inputs: Vec<PathBuf>,
}

fn revision(root: &Path) -> Option<Revision> {
    match read_revision(root) {
        Ok(repo) => Some(repo),
        Err(error) => {
            eprintln!("warning: omitting SBOM Git information for {}: {error}", root.display());
            None
        }
    }
}

fn read_revision(root: &Path) -> Result<Revision, String> {
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .arg("--no-optional-locks")
            .args(args)
            .output()
            .map_err(|e| format!("Cannot run git in {}: {e}", root.display()))?;
        if !output.status.success() {
            return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr)));
        }
        String::from_utf8(output.stdout).map_err(|e| e.to_string())
    };
    let info = git(&["rev-parse", "--path-format=absolute", "--git-path", "HEAD", "--git-common-dir", "HEAD"])?;
    let fields = info.lines().collect::<Vec<_>>();
    let [head, common, commit] = fields.as_slice() else {
        return Err(format!("Cannot resolve Git revision for {}", root.display()));
    };
    // Track both checkout changes and new commits on the current branch, including worktrees.
    let mut inputs = vec![PathBuf::from(head)];
    let head_text = fs::read_to_string(head).map_err(|e| format!("Cannot read {head}: {e}"))?;
    if let Some(branch) = head_text.trim().strip_prefix("ref: ") {
        let reference = Path::new(common).join(branch);
        if reference.is_file() {
            inputs.push(reference);
        } else if Path::new(common).join("packed-refs").is_file() {
            inputs.push(Path::new(common).join("packed-refs"));
        }
    }
    let dirty = !git(&["status", "--porcelain", "--untracked-files=normal"])?.is_empty();
    Ok(Revision { commit: (*commit).to_owned(), dirty, inputs })
}

fn metadata<T: serde::de::DeserializeOwned>(manifest: &Path, args: &[&str]) -> Result<T, String> {
    let cargo = env::var_os("CARGO").ok_or("Missing CARGO")?;
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked", "--manifest-path"])
        .arg(manifest)
        .args(args)
        .output()
        .map_err(|e| format!("Cannot run cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!("cargo metadata failed: {}", String::from_utf8_lossy(&output.stderr)));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("Invalid Cargo metadata: {e}"))
}

fn compiler_version() -> Result<String, String> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc).arg("-vV").output().map_err(|e| format!("Cannot run rustc: {e}"))?;
    if !output.status.success() {
        return Err(format!("rustc -vV failed: {}", String::from_utf8_lossy(&output.stderr)));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("release: ").map(str::to_owned))
        .ok_or_else(|| "Missing release in rustc -vV output".into())
}

fn document(
    metadata: &Metadata,
    build: &Build,
    platform: Option<&Revision>,
    options: &SbomOptions,
    checkouts: &mut BTreeMap<PathBuf, Option<Revision>>,
) -> Result<Value, String> {
    if metadata.version != 1 {
        return Err(format!("Unsupported Cargo metadata version {}", metadata.version));
    }
    let resolve = &metadata.resolve;
    let root = resolve.nodes.iter().find(|node| node.id == resolve.root).ok_or("Missing Cargo root node")?;
    let packages: BTreeMap<_, _> = metadata.packages.iter().map(|p| (&p.id, p)).collect();
    let firmware_package = packages.get(&root.id).ok_or("Missing Cargo root package")?;

    let mut components = BTreeMap::new();
    for edge in &root.deps {
        if !edge.dep_kinds.iter().any(|dep| dep.kind.is_none()) {
            continue;
        }
        let package = packages.get(&edge.pkg).ok_or_else(|| format!("Missing Cargo package {}", edge.pkg))?;
        let id = format!("{}@{}", package.name, package.version);
        let mut component = serde_json::Map::from_iter([
            ("type".into(), json!("library")),
            ("name".into(), json!(package.name)),
            ("version".into(), json!(package.version)),
            ("bom-ref".into(), json!(id)),
        ]);
        if package.source.as_deref() == Some(CRATES_IO_SOURCE) {
            // A Cargo purl defaults to crates.io. Encode the SemVer build metadata separator.
            let version = package.version.replace('+', "%2B");
            component.insert("purl".into(), json!(format!("pkg:cargo/{}@{version}", package.name)));
        }
        if package.source.is_none()
            && let Some(path) = package.manifest_path.ancestors().find(|p| p.join(".git").exists())
            && let Some(repo) = checkouts.entry(path.to_owned()).or_insert_with_key(|root| revision(root)).as_ref()
        {
            component.insert("pedigree".into(), json!({"commits":[{"uid":repo.commit}]}));
            component.insert("properties".into(), json!([{"name":"patina:dirty","value":repo.dirty.to_string()}]));
        }
        if components.insert(id.clone(), component).is_some() {
            return Err(format!("Ambiguous direct dependency {id} in Cargo SBOM"));
        }
    }
    let mut features = root.features.clone();
    features.sort();
    let mut firmware = serde_json::Map::from_iter([
        ("type".into(), json!("firmware")),
        ("name".into(), json!(build.binary)),
        ("version".into(), json!(firmware_package.version)),
        ("bom-ref".into(), json!(build.binary)),
    ]);
    let mut properties = Vec::new();
    if let Some(repo) = platform {
        firmware.insert("pedigree".into(), json!({"commits":[{"uid":repo.commit}]}));
        properties.push(json!({"name":"patina:dirty","value":repo.dirty.to_string()}));
    }
    properties.extend([
        json!({"name":"patina:target","value":build.target}),
        json!({"name":"patina:rustc","value":build.rustc}),
        json!({"name":"patina:features","value":features.join(",")}),
        json!({"name":"patina:scope","value":"direct normal Cargo dependencies"}),
    ]);
    firmware.insert("properties".into(), Value::Array(properties));
    if let Some(oem) = &options.oem {
        firmware.insert("manufacturer".into(), json!({"name":oem}));
    }
    Ok(json!({
        "bomFormat":"CycloneDX", "specVersion":"1.6", "version":1,
        "metadata":{"component":firmware},
        "components":components.values().collect::<Vec<_>>(),
        "dependencies":[{"ref":build.binary, "dependsOn":components.keys().collect::<Vec<_>>()}]
    }))
}

fn serialize(document: &Value) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(document).map_err(|e| e.to_string())?;
    let payload = miniz_oxide::deflate::compress_to_vec_zlib(&json, 9);
    let size = u32::try_from(payload.len()).map_err(|_| "SBOM payload exceeds UINT32")?;
    // Revision 5 SBOM table entry: compressed flag, zlib, CycloneDX and DXE_CORE_ID.
    let mut entry = vec![5, 26, 0];
    entry.extend(size.to_le_bytes());
    entry.extend([1, 1, 1]);
    entry.extend(uuid::uuid!("23c9322f-2af2-476a-bc4c-26bc88266c71").to_bytes_le());
    entry.extend(payload);
    Ok(entry)
}

fn manifest_path() -> syn::Result<PathBuf> {
    env::var_os("CARGO_MANIFEST_PATH")
        .map(PathBuf::from)
        .ok_or_else(|| syn::Error::new(Span::call_site(), "Missing CARGO_MANIFEST_PATH"))
}

fn build_entry(
    manifest: &Path,
    binary: String,
    target: String,
    features: &[String],
    options: &SbomOptions,
) -> Result<TokenStream, String> {
    let mut args = vec!["--filter-platform", &target, "--no-default-features"];
    let features = features.join(",");
    if !features.is_empty() {
        args.extend(["--features", &features]);
    }
    let metadata = metadata(manifest, &args)?;
    let build = Build { binary, target, rustc: compiler_version()? };
    let platform = revision(manifest.parent().ok_or("Missing Cargo manifest directory")?);
    let mut checkouts = BTreeMap::new();
    let doc = document(&metadata, &build, platform.as_ref(), options, &mut checkouts)?;
    let bytes = serialize(&doc)?;
    let length = bytes.len();
    let data = Literal::byte_string(&bytes);
    // Track Git references in rustc's dep-info, not in the firmware.
    let inputs = platform
        .iter()
        .chain(checkouts.values().flatten())
        .flat_map(|repo| &repo.inputs)
        .map(|p| p.to_string_lossy().into_owned());
    Ok(quote! {
        #(const _: &[u8] = ::core::include_bytes!(#inputs);)*
        #[used]
        // SAFETY: The platform reserves this section for one immutable, byte-aligned entry.
        #[unsafe(link_section = ".sbom")]
        static PATINA_DXE_CORE_SBOM: [u8; #length] = *#data;
    })
}

pub(super) fn expand(args: TokenStream) -> syn::Result<TokenStream> {
    let options = SbomOptions::parse(args)?;
    expand_for_manifest(&manifest_path()?, options)
}

fn expand_for_manifest(manifest: &Path, options: SbomOptions) -> syn::Result<TokenStream> {
    let workspace: Workspace = metadata(manifest, &["--no-deps"]).map_err(|e| syn::Error::new(Span::call_site(), e))?;
    let member = workspace
        .packages
        .iter()
        .find(|p| p.manifest_path == manifest)
        .ok_or_else(|| syn::Error::new(Span::call_site(), "Missing binary package in Cargo metadata"))?;
    let features = member.features.keys();
    let oem = options.oem.map(|name| quote!(#[sbom_oem(#name)]));

    // rustc evaluates cfg_attr in the consuming binary, not in the host proc-macro crate.
    Ok(quote! {
        const _: () = {
            #[derive(::patina_dxe_core::__GenerateSbom)]
            #oem
            #[cfg_attr(all(target_os = "uefi", target_arch = "x86_64"), sbom_target("x86_64-unknown-uefi"))]
            #[cfg_attr(all(target_os = "uefi", target_arch = "aarch64"), sbom_target("aarch64-unknown-uefi"))]
            #(#[cfg_attr(feature = #features, sbom_feature(#features))])*
            struct SbomInputs;
        };
    })
}

pub(super) fn generate(input: TokenStream) -> syn::Result<TokenStream> {
    let binary = env::var("CARGO_BIN_NAME")
        .map_err(|_| syn::Error::new(Span::call_site(), "Invoke embed_sbom! in the DXE Core binary crate"))?;
    generate_for_binary(input, &manifest_path()?, binary)
}

fn generate_for_binary(input: TokenStream, manifest: &Path, binary: String) -> syn::Result<TokenStream> {
    let input = syn::parse2::<syn::DeriveInput>(input)?;
    let mut target = None;
    let mut features = Vec::new();
    let mut options = SbomOptions::default();
    for attr in input.attrs {
        if attr.path().is_ident("sbom_target") {
            target = Some(attr.parse_args::<syn::LitStr>()?.value());
        } else if attr.path().is_ident("sbom_feature") {
            features.push(attr.parse_args::<syn::LitStr>()?.value());
        } else if attr.path().is_ident("sbom_oem") {
            options.oem = Some(attr.parse_args::<syn::LitStr>()?.value());
        }
    }
    let target =
        target.ok_or_else(|| syn::Error::new(Span::call_site(), "embed_sbom! requires x86_64 or aarch64 UEFI"))?;
    build_entry(manifest, binary, target, &features, &options).map_err(|e| syn::Error::new(Span::call_site(), e))
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use patina::{guid::DXE_CORE_ID, uefi::acpi_table::sbom::*};

    fn test_metadata() -> Metadata {
        serde_json::from_value(json!({
            "version":1,
            "packages":[
                {"id":"a", "name":"log", "version":"0.4.35", "source":CRATES_IO_SOURCE, "manifest_path":"private/log/Cargo.toml"},
                {"id":"b", "name":"platform", "version":"1.0.0", "source":null, "manifest_path":"private/platform/Cargo.toml"},
                {"id":"c", "name":"helper", "version":"2.0.0", "source":"registry", "manifest_path":"private/helper/Cargo.toml"},
                {"id":"d", "name":"driver", "version":"1.2.3", "source":"git", "manifest_path":"private/driver/Cargo.toml"}
            ],
            "resolve":{"root":"b","nodes":[
                {"id":"a","features":[],"deps":[{"pkg":"c","dep_kinds":[{"kind":null}]}]},
                {"id":"b","features":["x64","debugger"],"deps":[
                    {"name":"renamed_log","pkg":"a","dep_kinds":[{"kind":null}]},
                    {"pkg":"c","dep_kinds":[{"kind":"build"},{"kind":"dev"}]},
                    {"pkg":"d","dep_kinds":[{"kind":"build"},{"kind":null}]}
                ]}
            ]}
        }))
        .unwrap()
    }

    fn test_build() -> Build {
        Build { binary: "example_dxe".into(), target: "x86_64-unknown-uefi".into(), rustc: "1.99.1".into() }
    }

    fn generate_doc(input: &Metadata, options: &SbomOptions) -> Result<Value, String> {
        let revision = Revision { commit: "abcdef".into(), dirty: true, inputs: vec![] };
        document(input, &test_build(), Some(&revision), options, &mut BTreeMap::new())
    }

    fn generate_test_binary(input: TokenStream) -> syn::Result<TokenStream> {
        generate_for_binary(input, Path::new(env!("CARGO_MANIFEST_PATH")), "example_dxe".into())
    }

    #[test]
    fn test_sbom_expansion_forwards_oem_and_gates_package_features() {
        let options = SbomOptions::parse(quote!(Oem = "Example Devices, Inc.")).unwrap();
        let output = expand_for_manifest(Path::new(env!("CARGO_MANIFEST_PATH")), options).unwrap().to_string();
        assert!(output.contains(&quote!(#[sbom_oem("Example Devices, Inc.")]).to_string()));
        let feature = quote!(#[cfg_attr(feature = "unstable-sbom", sbom_feature("unstable-sbom"))]);
        assert!(output.contains(&feature.to_string()));
        assert!(!output.contains("miniz_oxide"));
    }

    #[test]
    fn test_sbom_binary_environment() {
        // Supply rustc's per-binary environment without mutating the parallel test runner.
        if env::var_os("SBOM_TEST_CHILD").is_none() {
            let output = Command::new(env::current_exe().unwrap())
                .args(["--exact", "sbom_macro::tests::test_sbom_binary_environment"])
                .env("SBOM_TEST_CHILD", "1")
                .env("CARGO_MANIFEST_PATH", env!("CARGO_MANIFEST_PATH"))
                .env("CARGO_BIN_NAME", "platform_dxe")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let inputs = expand(quote!()).unwrap().to_string();
        assert!(!inputs.contains("sbom_oem"));
        assert!(inputs.contains(&quote!(sbom_target("x86_64-unknown-uefi")).to_string()));
        let output = generate(quote! {
            #[sbom_target("x86_64-unknown-uefi")]
            struct SbomInputs;
        })
        .unwrap();
        let doc = embedded_document(output);
        let firmware = &doc["metadata"]["component"];
        assert_eq!(firmware["name"], "platform_dxe");
        assert_eq!(firmware["version"], env!("CARGO_PKG_VERSION"));
        assert!(firmware.get("manufacturer").is_none());
        let properties = firmware["properties"].as_array().unwrap();
        assert!(properties.iter().any(|p| p["name"] == "patina:target" && p["value"] == "x86_64-unknown-uefi"));
    }

    fn embedded_document(output: TokenStream) -> Value {
        assert!(output.to_string().contains(&quote!(#[unsafe(link_section = ".sbom")]).to_string()));
        let file = syn::parse2::<syn::File>(output).unwrap();
        let Some(syn::Item::Static(item)) = file.items.last() else { panic!("missing SBOM static") };
        let syn::Expr::Unary(expr) = &*item.expr else { panic!("expected dereferenced byte string") };
        let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::ByteStr(data), .. }) = &*expr.expr else {
            panic!("missing SBOM bytes");
        };
        let bytes = data.value();
        let entry = SbomEntryView::parse(&bytes).unwrap();
        let json = miniz_oxide::inflate::decompress_to_vec_zlib(entry.payload()).unwrap();
        serde_json::from_slice(&json).unwrap()
    }

    #[test]
    fn test_sbom_embedded_entry_tracks_optional_dependencies() {
        // Use this crate's own manifest to exercise Cargo resolution without a fixture project.
        for features in [vec![], vec!["unstable-sbom"]] {
            let output = generate_test_binary(quote! {
                #[sbom_target("aarch64-unknown-uefi")]
                #[sbom_oem("Example")]
                #(#[sbom_feature(#features)])*
                struct SbomInputs;
            })
            .unwrap();
            let doc = embedded_document(output);
            let firmware = &doc["metadata"]["component"];
            assert_eq!(firmware["name"], "example_dxe");
            assert_eq!(firmware["manufacturer"]["name"], "Example");
            let properties = firmware["properties"].as_array().unwrap();
            assert!(properties.iter().any(|p| p["name"] == "patina:target" && p["value"] == "aarch64-unknown-uefi"));
            assert!(properties.iter().any(|p| p["name"] == "patina:features" && p["value"] == features.join(",")));
            let components = doc["components"].as_array().unwrap();
            let miniz = components.iter().find(|c| c["name"] == "miniz_oxide");
            assert_eq!(miniz.is_some(), !features.is_empty());
            if let Some(component) = miniz {
                let version = component["version"].as_str().unwrap();
                assert_eq!(component["purl"], format!("pkg:cargo/miniz_oxide@{version}"));
            }
            assert!(!components.iter().any(|c| c["name"] == "patina"));
        }
    }

    #[test]
    fn test_sbom_reports_cargo_resolution_failure() {
        let error = generate_test_binary(quote! {
            #[sbom_target("x86_64-unknown-uefi")]
            #[sbom_feature("nonexistent-feature")]
            struct SbomInputs;
        })
        .unwrap_err();
        assert!(error.to_string().contains("cargo metadata failed"));
        assert!(error.to_string().contains("nonexistent-feature"));
    }

    #[test]
    fn test_sbom_local_dependency_uses_its_own_git_revision() {
        let mut input = test_metadata();
        let driver = input.packages.last_mut().unwrap();
        driver.source = None;
        driver.manifest_path = PathBuf::from(env!("CARGO_MANIFEST_PATH"));
        let local = revision(driver.manifest_path.parent().unwrap());
        let doc = generate_doc(&input, &SbomOptions::default()).unwrap();
        let components = doc["components"].as_array().unwrap();
        let driver = components.iter().find(|c| c["name"] == "driver").unwrap();
        assert!(driver.get("purl").is_none());
        if let Some(local) = local {
            assert_eq!(driver["pedigree"]["commits"][0]["uid"], local.commit);
            assert_eq!(driver["properties"][0]["value"], local.dirty.to_string());
        } else {
            assert!(driver.get("pedigree").is_none());
            assert!(driver.get("properties").is_none());
        }
    }

    #[test]
    fn test_sbom_without_git_keeps_build_and_dependency_metadata() {
        let input = test_metadata();
        let options = SbomOptions::default();
        let unavailable = revision(Path::new(env!("CARGO_MANIFEST_PATH")));
        let doc = document(&input, &test_build(), unavailable.as_ref(), &options, &mut BTreeMap::new()).unwrap();
        let firmware = &doc["metadata"]["component"];
        assert!(firmware.get("pedigree").is_none());
        let properties = firmware["properties"].as_array().unwrap();
        assert!(!properties.iter().any(|p| p["name"] == "patina:dirty"));
        assert!(properties.iter().any(|p| p["name"] == "patina:target" && p["value"] == "x86_64-unknown-uefi"));
        let with_git = generate_doc(&input, &options).unwrap();
        assert_eq!(doc["components"], with_git["components"]);
        assert_eq!(doc["dependencies"], with_git["dependencies"]);
    }

    #[test]
    fn test_sbom_oem_identifies_only_the_firmware() {
        let input = test_metadata();
        let build = |args| generate_doc(&input, &SbomOptions::parse(args).unwrap()).unwrap();
        let bare = build(quote!());
        assert!(bare.pointer("/metadata/component/manufacturer").is_none());
        let named = build(quote!(Oem = OpenDevicePartnership,));
        assert_eq!(named.pointer("/metadata/component/manufacturer"), Some(&json!({"name":"OpenDevicePartnership"})));
        assert_eq!(named.get("components"), bare.get("components"));
        assert_eq!(named.get("dependencies"), bare.get("dependencies"));
        let quoted = build(quote!(Oem = "Example Devices, Inc."));
        assert_eq!(quoted.pointer("/metadata/component/manufacturer/name"), Some(&json!("Example Devices, Inc.")));
    }

    #[test]
    fn test_sbom_requires_a_supported_binary_target() {
        let result = generate_test_binary(quote! {
            #[sbom_feature("x64")]
            struct SbomInputs;
        });
        assert!(result.unwrap_err().to_string().contains("requires x86_64 or aarch64 UEFI"));
    }

    #[test]
    fn test_sbom_rejects_invalid_options_before_generation() {
        for args in [
            quote!(Oem = A, Oem = B),
            quote!(Oem = "   "),
            quote!(Oem = config::OEM),
            quote!(Oem = 42),
            quote!(Oem),
            quote!(Unknown = A),
        ] {
            assert!(SbomOptions::parse(args).is_err());
        }
    }

    #[test]
    fn test_sbom_purl_identifies_only_crates_io_packages() {
        let mut input = test_metadata();
        input.packages[0].version = "0.4.35+123".into();
        let doc = generate_doc(&input, &SbomOptions::default()).unwrap();
        let components = doc["components"].as_array().unwrap();
        let log = components.iter().find(|c| c["name"] == "log").unwrap();
        assert_eq!(log["purl"], "pkg:cargo/log@0.4.35%2B123");
        assert_eq!(log["bom-ref"], "log@0.4.35+123");
        assert!(components.iter().find(|c| c["name"] == "driver").unwrap().get("purl").is_none());

        input.packages[0].source = Some("registry+https://example.org/index".into());
        let private = generate_doc(&input, &SbomOptions::default()).unwrap();
        assert!(private["components"].as_array().unwrap().iter().all(|c| c.get("purl").is_none()));
        assert_eq!(private["dependencies"], doc["dependencies"]);
    }

    #[test]
    fn test_sbom_round_trip_direct_dependencies_and_provenance() {
        let doc = generate_doc(&test_metadata(), &SbomOptions::default()).unwrap();
        let bytes = serialize(&doc).unwrap();
        let entry = SbomEntryView::parse(&bytes).unwrap();
        assert_eq!(entry.source_guid(), Some(DXE_CORE_ID));
        assert_eq!(entry.flags(), ACPI_SBOM_TABLE_ENTRY_FLAG_COMPRESSED);
        assert_eq!(entry.compression(), ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_ZLIB);
        assert_eq!(entry.format(), ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_CYCLONEDX);
        let json = miniz_oxide::inflate::decompress_to_vec_zlib(entry.payload()).unwrap();
        let decoded: Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, doc);
        assert_eq!(doc.pointer("/metadata/component/version"), Some(&json!("1.0.0")));
        assert_eq!(doc.pointer("/metadata/component/pedigree/commits/0/uid"), Some(&json!("abcdef")));
        assert_eq!(
            doc.get("dependencies"),
            Some(&json!([{
                "ref":"example_dxe","dependsOn":["driver@1.2.3","log@0.4.35"]
            }]))
        );
        assert_eq!(doc.get("components").and_then(Value::as_array).unwrap().len(), 2);
        assert!(!doc.to_string().contains("private"));
    }

    #[test]
    fn test_sbom_rejects_unsupported_schema_and_broken_edges() {
        let mut input = test_metadata();
        let options = SbomOptions::default();
        input.version = 2;
        assert!(generate_doc(&input, &options).is_err());
        input.version = 1;
        input.packages.pop();
        assert!(generate_doc(&input, &options).unwrap_err().contains("Missing Cargo package d"));
        input.resolve.root = "missing".into();
        assert!(generate_doc(&input, &options).unwrap_err().contains("Missing Cargo root node"));
    }

    #[test]
    fn test_sbom_rejects_ambiguous_sources() {
        let mut input = test_metadata();
        let other = input.packages.last_mut().unwrap();
        other.name = "log".into();
        other.version = "0.4.35".into();
        assert!(generate_doc(&input, &SbomOptions::default()).unwrap_err().contains("log@0.4.35"));
    }
}
