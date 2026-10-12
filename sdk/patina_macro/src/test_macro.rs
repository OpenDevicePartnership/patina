//! This crate provides a procedural macro for creating UEFI tests.
//!
//! The macro is used as an attribute on a function and will generate a test case that is automatically
//! discovered and run by the UEFI test runner.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use std::collections::HashMap;

use quote::{ToTokens, format_ident, quote};
use syn::{
    Attribute, ItemFn, Meta, Token, Type,
    ext::IdentExt,
    parse::{Parse, ParseStream, Parser},
    punctuated::Punctuated,
    spanned::Spanned,
};

const KEY_SHOULD_FAIL: &str = "should_fail";
const KEY_FAIL_MSG: &str = "fail_msg";
const KEY_SKIP: &str = "skip";
const KEY_TRIGGER: &str = "trigger";
const KEY_CATEGORY: &str = "category";
const KEY_MODIFIERS: &str = "modifiers";

struct MetadataName(syn::LitStr);

impl Parse for MetadataName {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let ident = input.call(syn::Ident::parse_any)?;
        let mut name = ident.unraw().to_string();
        if !name.is_ascii() {
            return Err(syn::Error::new(ident.span(), "Category and modifier names must be ASCII identifiers"));
        }
        name.make_ascii_lowercase();
        Ok(Self(syn::LitStr::new(&name, ident.span())))
    }
}
const KEY_COMPONENT_ID: &str = "component_id";

pub fn patina_test2(stream: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    let mut item = match syn::parse2::<ItemFn>(stream) {
        Ok(i) => i,
        Err(e) => return e.to_compile_error(),
    };

    let test_case_config = match process_attributes(&mut item) {
        Ok(cfg) => cfg,
        Err(e) => return e.to_compile_error(),
    };

    generate_expanded_test_case(&item, &test_case_config)
}

/// Processes the attributes our macro cares about, but does not generate any test case code.
pub fn patina_test_feature_off(stream: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    let mut item = match syn::parse2::<ItemFn>(stream) {
        Ok(i) => i,
        Err(e) => return e.to_compile_error(),
    };

    // Filter out our custom attributes so that we don't confuse the compiler with unexpected attributes.
    let _ = match process_attributes(&mut item) {
        Ok(cfg) => cfg,
        Err(e) => return e.to_compile_error(),
    };

    handle_feature_off(item)
}

fn add_error(result: &mut syn::Result<()>, error: syn::Error) {
    match result {
        Ok(()) => *result = Err(error),
        Err(existing) => existing.combine(error),
    }
}

/// Consumes any attributes owned by `patina_test` and returns a map of the configuration.
fn process_attributes(item: &mut ItemFn) -> syn::Result<HashMap<&'static str, proc_macro2::TokenStream>> {
    let mut map = HashMap::new();

    map.insert(KEY_SHOULD_FAIL, quote! {false});
    map.insert(KEY_FAIL_MSG, quote! {None});
    map.insert(KEY_SKIP, quote! {false});
    map.insert(KEY_TRIGGER, quote! { &[patina_test::__private_api::TestTrigger::Manual] });
    map.insert(KEY_CATEGORY, quote! {None});
    map.insert(KEY_MODIFIERS, quote! {&[]});
    map.insert(KEY_COMPONENT_ID, quote! {None});

    let mut triggers = Vec::new();
    let mut category = None;
    let mut category_seen = false;
    let mut modifiers = Vec::new();
    let mut component_seen = false;

    let mut result = Ok(());
    item.attrs.retain(|attr| {
        if attr.path().is_ident("patina_test") {
            return false;
        }
        if attr.path().is_ident("should_fail") {
            let (should_fail, fail_msg) = parse_should_fail_attr(attr);
            map.insert(KEY_SHOULD_FAIL, should_fail);
            map.insert(KEY_FAIL_MSG, fail_msg);
            return false;
        }
        if attr.path().is_ident("skip") {
            let skip = parse_skip_attr(attr);
            map.insert(KEY_SKIP, skip);
            return false;
        }
        if attr.path().is_ident("category") {
            if category_seen {
                add_error(&mut result, syn::Error::new(attr.span(), "Only one category is allowed"));
            }
            match attr.parse_args::<MetadataName>() {
                Ok(MetadataName(value)) if !category_seen => category = Some(value),
                Ok(_) => {}
                Err(e) => add_error(&mut result, e),
            }
            category_seen = true;
            return false;
        }
        if attr.path().is_ident("modifier") {
            match attr.parse_args_with(Punctuated::<MetadataName, Token![,]>::parse_terminated) {
                Ok(values) if !values.is_empty() => {
                    modifiers.extend(values.into_iter().map(|value| value.0));
                }
                Ok(_) => {
                    add_error(&mut result, syn::Error::new(attr.span(), "Expected at least one modifier identifier"));
                }
                Err(e) => add_error(&mut result, e),
            }
            return false;
        }
        if attr.path().is_ident("on") {
            match parse_on_attr(attr) {
                Ok(tokens) => {
                    triggers.push(tokens);
                    return false;
                }
                Err(e) => {
                    add_error(&mut result, e);
                    return false;
                }
            };
        }
        if attr.path().is_ident("requires") {
            if component_seen {
                add_error(
                    &mut result,
                    syn::Error::new(
                        attr.span(),
                        "Only one #[requires(component = ComponentType)] attribute is supported.",
                    ),
                );
            }
            match parse_requires_attr(attr) {
                Ok(tokens) if !component_seen => {
                    map.insert(KEY_COMPONENT_ID, tokens);
                }
                Ok(_) => {}
                Err(error) => add_error(&mut result, error),
            }
            component_seen = true;
            return false;
        }
        true
    });

    // If any triggers were specified, override the default
    if !triggers.is_empty() {
        let trigger_tokens = quote! { &[#(#triggers),*] };
        map.insert(KEY_TRIGGER, trigger_tokens);
    }
    if let Some(category) = category {
        map.insert(KEY_CATEGORY, quote! {Some(#category)});
    }
    if !modifiers.is_empty() {
        map.insert(KEY_MODIFIERS, quote! {&[#(#modifiers),*]});
    }

    result.map(|()| map)
}

fn parse_requires_attr(attr: &Attribute) -> syn::Result<proc_macro2::TokenStream> {
    let Meta::List(list) = &attr.meta else {
        return Err(syn::Error::new(attr.span(), "Expected #[requires(component = ComponentType)]."));
    };

    let requirements = Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())?;
    if requirements.len() != 1 {
        return Err(syn::Error::new(attr.span(), "Expected #[requires(component = ComponentType)]."));
    }
    let Some(Meta::NameValue(requirement)) = requirements.first() else {
        return Err(syn::Error::new(attr.span(), "Expected #[requires(component = ComponentType)]."));
    };
    if !requirement.path.is_ident("component") {
        return Err(syn::Error::new(requirement.path.span(), "Only the `component` requirement is supported."));
    }

    let component = syn::parse2::<Type>(requirement.value.to_token_stream())?;
    Ok(quote! {
        Some(|| core::any::TypeId::of::<#component>())
    })
}

/// Adds an `#[allow(dead_code)]` attribute to the function to prevent warnings.
fn handle_feature_off(mut item: ItemFn) -> proc_macro2::TokenStream {
    let allow_dead_code: Attribute = syn::parse_quote! {#[allow(dead_code)]};
    item.attrs.push(allow_dead_code);
    item.to_token_stream()
}

// Returns (`should_fail`, `fail_msg`) as a token stream for placement in the expanded code
fn parse_should_fail_attr(attr: &Attribute) -> (proc_macro2::TokenStream, proc_macro2::TokenStream) {
    // CASE1: #[should_fail = "message"]
    if let Meta::NameValue(nv) = &attr.meta
        && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) = &nv.value
    {
        return (quote! {true}, quote! {Some(#s)});
    }
    // CASE2: #[should_fail]
    if let Meta::Path(_) = &attr.meta {
        return (quote! {true}, quote! {None});
    }
    panic!("#[should_fail] attribute must be a string literal. e.g. #[should_fail] or #[should_fail = \"message\"]");
}

// Returns `skip` as a token stream for placement in the expanded code
fn parse_skip_attr(attr: &Attribute) -> proc_macro2::TokenStream {
    // CASE1: #[skip]
    if let Meta::Path(_) = &attr.meta {
        return quote! {true};
    }
    panic!("#[skip] attribute must be empty. e.g. #[skip]");
}

// returns a token stream for the trigger struct field
fn parse_on_attr(attr: &Attribute) -> syn::Result<proc_macro2::TokenStream> {
    // Attribute starts with "on". Lets make sure its of the format "on(...)".
    if let Meta::List(ml) = &attr.meta {
        let parser = Punctuated::<Meta, Token![,]>::parse_terminated;

        // For now, we only support a single key-value pair in the list so we can just return an error if anything
        // else is found. This makes for less code to change if we add more config.
        #[allow(clippy::never_loop)]
        for meta in parser.parse2(ml.tokens.clone())? {
            match meta {
                // CASE1: $[on(event = module_path_to_guid)]
                Meta::NameValue(nv) if nv.path.is_ident("event") => {
                    let value = &nv.value;
                    return Ok(quote! {
                        patina_test::__private_api::TestTrigger::Event(#value)
                    });
                }
                // CASE2: $[on(timer = interval_in_100ns_units)]
                Meta::NameValue(nv) if nv.path.is_ident("timer") => {
                    let value = &nv.value;
                    return Ok(quote! {
                        patina_test::__private_api::TestTrigger::Timer(#value)
                    });
                }
                // No other cases are supported right now.
                _ => {
                    return Err(syn::Error::new(
                        meta.span(),
                        "Unsupported attribute key. See patina_test::__private_api::TestTrigger for supported keys.",
                    ));
                }
            }
        }
    }
    Err(syn::Error::new(attr.span(), "Expected valid attribute format. e.g. #[on(...)]"))
}

fn generate_expanded_test_case(
    item: &ItemFn,
    test_case_config: &HashMap<&'static str, proc_macro2::TokenStream>,
) -> proc_macro2::TokenStream {
    let fn_name = &item.sig.ident; // The Component function's name
    let struct_name = format_ident!("__{}_TestCase", fn_name);

    // Extract the configuration
    let should_fail =
        test_case_config.get(KEY_SHOULD_FAIL).expect("All configuration should have a default value set.");
    let fail_msg = test_case_config.get(KEY_FAIL_MSG).expect("All configuration should have a default value set.");
    let skip = test_case_config.get(KEY_SKIP).expect("All configuration should have a default value set.");
    let trigger = test_case_config.get(KEY_TRIGGER).expect("All configuration should have a default value set.");
    let category = test_case_config.get(KEY_CATEGORY).expect("All configuration should have a default value set.");
    let modifiers = test_case_config.get(KEY_MODIFIERS).expect("All configuration should have a default value set.");
    let component_id =
        test_case_config.get(KEY_COMPONENT_ID).expect("All configuration should have a default value set.");

    let expanded = quote! {
        #[patina_test::linkme::distributed_slice(patina_test::__private_api::TEST_CASES)]
        #[linkme(crate = patina_test::linkme)]
        #[allow(non_upper_case_globals)]
        static #struct_name: patina_test::__private_api::TestCase =
        patina_test::__private_api::TestCase {
            name: concat!(module_path!(), "::", stringify!(#fn_name)),
            category: #category,
            modifiers: #modifiers,
            component_id: #component_id,
            triggers: #trigger,
            skip: #skip,
            should_fail: #should_fail,
            fail_msg: #fail_msg,
            func: |storage| patina_test::__private_api::FunctionTest::new(#fn_name).run(storage.into()),
        };
        #item
    };

    expanded
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_attr_on_non_fn() {
        let stream = quote! {
            #[patina_test]
            struct MyStruct;
        };

        let expected = quote! {
            ::core::compile_error ! { "expected `fn`" }
        };

        assert_eq!(patina_test2(stream).to_string(), expected.to_string(),);
    }

    #[test]
    fn test_standard_use_case() {
        let stream = quote! {
            #[patina_test]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream);
        let expected = quote! {
                #[patina_test::linkme::distributed_slice(patina_test::__private_api::TEST_CASES)]
                #[linkme(crate = patina_test::linkme)]
                #[allow(non_upper_case_globals)]
                static __my_test_case_TestCase: patina_test::__private_api::TestCase = patina_test::__private_api::TestCase {
                    name: concat!(module_path!(), "::", stringify!(my_test_case)),
                    category: None,
                    modifiers: &[],
                    component_id: None,
                    triggers: &[patina_test::__private_api::TestTrigger::Manual],
                    skip: false,
                    should_fail: false,
                    fail_msg: None,
                    func: |storage| patina_test::__private_api::FunctionTest::new(my_test_case).run(storage.into()),
                };
                fn my_test_case() -> Result {
                    assert!(true);
                }
        };

        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn test_with_skip_functionality() {
        let stream = quote! {
            #[patina_test]
            #[skip]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream);

        let expected = quote! {
            #[patina_test::linkme::distributed_slice(patina_test::__private_api::TEST_CASES)]
            #[linkme(crate = patina_test::linkme)]
            #[allow(non_upper_case_globals)]
            static __my_test_case_TestCase: patina_test::__private_api::TestCase =
            patina_test::__private_api::TestCase {
                name: concat!(module_path!(), "::", stringify!(my_test_case)),
                category: None,
                modifiers: &[],
                component_id: None,
                triggers: &[patina_test::__private_api::TestTrigger::Manual],
                skip: true,
                should_fail: false,
                fail_msg: None,
                func: |storage| patina_test::__private_api::FunctionTest::new(my_test_case).run(storage.into()),
            };
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn test_parse_should_fail_attr() {
        let attr = syn::parse_quote! { #[should_fail] };
        let (should_fail, fail_msg) = parse_should_fail_attr(&attr);
        assert_eq!(should_fail.to_string(), "true");
        assert_eq!(fail_msg.to_string(), "None");

        let attr = syn::parse_quote! { #[should_fail = "message"] };
        let (should_fail, fail_msg) = parse_should_fail_attr(&attr);
        assert_eq!(should_fail.to_string(), "true");
        assert_eq!(fail_msg.to_string(), "Some (\"message\")");

        let attr = syn::parse_quote! { #[should_fail = 42] };
        assert!(::std::panic::catch_unwind(|| parse_should_fail_attr(&attr)).is_err());

        let attr = syn::parse_quote! { #[should_fail("message")] };
        assert!(::std::panic::catch_unwind(|| parse_should_fail_attr(&attr)).is_err());

        let attr = syn::parse_quote! { #[should_fail("message", "junk")] };
        assert!(::std::panic::catch_unwind(|| parse_should_fail_attr(&attr)).is_err());
    }

    #[test]
    fn test_parse_skip_attr() {
        let attr = syn::parse_quote! { #[skip] };
        let skip = parse_skip_attr(&attr);
        assert_eq!(skip.to_string(), "true");

        let attr = syn::parse_quote! { #[skip = "message"] };
        assert!(::std::panic::catch_unwind(|| parse_skip_attr(&attr)).is_err());

        let attr = syn::parse_quote! { #[skip("message")] };
        assert!(::std::panic::catch_unwind(|| parse_skip_attr(&attr)).is_err());

        let attr = syn::parse_quote! { #[skip("message", "junk")] };
        assert!(::std::panic::catch_unwind(|| parse_skip_attr(&attr)).is_err());
    }

    #[test]
    fn test_parse_requires_attr() {
        let attr = syn::parse_quote! { #[requires(component = crate::MyComponent)] };
        let component = parse_requires_attr(&attr).unwrap();
        let expected = quote! { Some(|| core::any::TypeId::of::<crate::MyComponent>()) };
        assert_eq!(component.to_string(), expected.to_string());

        let attr = syn::parse_quote! { #[requires(crate::MyComponent)] };
        assert!(parse_requires_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[requires(service = crate::MyService)] };
        assert!(parse_requires_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[requires = "MyComponent"] };
        assert!(parse_requires_attr(&attr).is_err());
    }

    #[test]
    fn test_parse_requires_attr_rejects_malformed_requirements() {
        let expected = "Expected #[requires(component = ComponentType)].";

        let attr = syn::parse_quote! { #[requires()] };
        assert_eq!(parse_requires_attr(&attr).unwrap_err().to_string(), expected);

        let attr = syn::parse_quote! { #[requires(component = crate::A, component = crate::B)] };
        assert_eq!(parse_requires_attr(&attr).unwrap_err().to_string(), expected);

        let attr = syn::parse_quote! { #[requires(component)] };
        assert_eq!(parse_requires_attr(&attr).unwrap_err().to_string(), expected);

        let attr = syn::parse_quote! { #[requires(service = crate::MyService)] };
        assert_eq!(
            parse_requires_attr(&attr).unwrap_err().to_string(),
            "Only the `component` requirement is supported."
        );

        let attr = syn::parse_quote! { #[requires(component = 42)] };
        assert!(parse_requires_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[requires(component = , )] };
        assert!(parse_requires_attr(&attr).is_err());
    }

    #[test]
    fn test_with_duplicate_component_requirement() {
        let stream = quote! {
            #[patina_test]
            #[requires(component = MyComponent)]
            #[requires(component = OtherComponent)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream).to_string();
        assert!(expanded.contains("compile_error"));
        assert!(expanded.contains("Only one #[requires(component = ComponentType)] attribute is supported."));
        assert!(!expanded.contains("TestCase"));
    }

    #[test]
    fn test_with_invalid_component_requirement() {
        let stream = quote! {
            #[patina_test]
            #[requires(service = MyService)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream).to_string();
        assert!(expanded.contains("compile_error"));
        assert!(expanded.contains("Only the `component` requirement is supported."));
        assert!(!expanded.contains("TestCase"));
    }

    #[test]
    fn test_feature_off_strips_component_requirement() {
        let stream = quote! {
            #[patina_test]
            #[requires(component = MyComponent)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test_feature_off(stream).to_string();
        assert!(!expanded.contains("requires"));
        assert!(!expanded.contains("TestCase"));
        assert!(expanded.contains("allow (dead_code)"));
    }

    #[test]
    fn test_feature_off_reports_errors() {
        let stream = quote! { struct NotAFunction; };
        let expanded = patina_test_feature_off(stream).to_string();
        assert!(expanded.contains("compile_error"));

        let stream = quote! {
            #[requires(service = MyService)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };
        let expanded = patina_test_feature_off(stream).to_string();
        assert!(expanded.contains("compile_error"));
        assert!(expanded.contains("Only the `component` requirement is supported."));
    }

    #[test]
    fn test_with_component_requirement() {
        let stream = quote! {
            #[patina_test]
            #[requires(component = MyComponent)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream);
        let expanded = expanded.to_string();
        assert!(expanded.contains("TypeId :: of :: < MyComponent >"));
        assert!(!expanded.contains("requires"));
    }

    #[test]
    fn test_process_on_event_attribute() {
        let attr = syn::parse_quote! { #[on(event = patina::guids::EVENT_GROUP_END_OF_DXE)] };
        let tokens = parse_on_attr(&attr).unwrap();

        let expected = quote! {
            patina_test::__private_api::TestTrigger::Event(patina::guids::EVENT_GROUP_END_OF_DXE)
        };
        assert_eq!(tokens.to_string(), expected.to_string());
    }

    #[test]
    fn test_improper_on_event_attribute() {
        let attr = syn::parse_quote! { #[on(event = )] };
        assert!(parse_on_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[on(junk = patina::guids::EVENT_GROUP_END_OF_DXE)] };
        assert!(parse_on_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[on()] };
        assert!(parse_on_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[on] };
        assert!(parse_on_attr(&attr).is_err());
    }

    #[test]
    fn test_process_on_timer_attribute() {
        let attr = syn::parse_quote! { #[on(timer = 1000000)] };
        let tokens = parse_on_attr(&attr).unwrap();

        let expected = quote! {
            patina_test::__private_api::TestTrigger::Timer(1000000)
        };
        assert_eq!(tokens.to_string(), expected.to_string());
    }

    #[test]
    fn test_improper_on_timer_attribute() {
        let attr = syn::parse_quote! { #[on(timer = )] };
        assert!(parse_on_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[on(junk = 1000000)] };
        assert!(parse_on_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[on()] };
        assert!(parse_on_attr(&attr).is_err());

        let attr = syn::parse_quote! { #[on] };
        assert!(parse_on_attr(&attr).is_err());
    }

    #[test]
    fn test_process_multiple_attributes() {
        let stream = quote! {
            #[patina_test]
            #[should_fail = "Expected Error"]
            #[skip]
            #[not_our_attr]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let mut test_fn = syn::parse2::<ItemFn>(stream).unwrap();
        let tc_cfg = process_attributes(&mut test_fn).unwrap();

        // Our attributes are consumed, Others are ignored.
        assert_eq!(test_fn.attrs.len(), 1);

        // Test proper configuration
        assert_eq!(tc_cfg.len(), 7); // If we add more attributes, this breaks, and we know to add more to the test.

        assert_eq!(tc_cfg.get(KEY_SHOULD_FAIL).unwrap().to_string(), "true");
        assert_eq!(tc_cfg.get(KEY_FAIL_MSG).unwrap().to_string(), "Some (\"Expected Error\")");
        assert_eq!(tc_cfg.get(KEY_SKIP).unwrap().to_string(), "true");
        assert_eq!(tc_cfg.get(KEY_COMPONENT_ID).unwrap().to_string(), "None");
        assert_eq!(
            tc_cfg.get(KEY_TRIGGER).unwrap().to_string(),
            "& [patina_test :: __private_api :: TestTrigger :: Manual]"
        );
        assert_eq!(tc_cfg.get(KEY_CATEGORY).unwrap().to_string(), "None");
        assert_eq!(tc_cfg.get(KEY_MODIFIERS).unwrap().to_string(), "& []");
    }

    #[test]
    fn test_metadata_attributes() {
        let input = quote! {
            #[category(custom_category)]
            #[modifier(slow, needs_reboot)]
            #[modifier(other)]
            fn my_test_case() -> Result { Ok(()) }
        };
        let mut item: ItemFn = syn::parse2(input.clone()).unwrap();
        let config = process_attributes(&mut item).unwrap();
        assert!(item.attrs.is_empty());
        assert_eq!(config[KEY_CATEGORY].to_string(), quote! {Some("custom_category")}.to_string());
        assert_eq!(config[KEY_MODIFIERS].to_string(), quote! {&["slow", "needs_reboot", "other"]}.to_string());

        let expanded = patina_test2(input.clone()).to_string();
        assert!(expanded.contains(&quote! {category: Some("custom_category")}.to_string()));
        assert!(expanded.contains(&quote! {modifiers: &["slow", "needs_reboot", "other"]}.to_string()));
        let disabled = patina_test_feature_off(input).to_string();
        assert!(!disabled.contains("category"));
        assert!(!disabled.contains("modifier"));
        assert!(disabled.contains("fn my_test_case"));
    }

    #[test]
    fn test_metadata_identifier_attributes() {
        let input = quote! {
            #[category(r#integration)]
            #[modifier(slow, heavy, type, r#type, match, r#match)]
            fn my_test_case() -> Result { Ok(()) }
        };
        let mut item: ItemFn = syn::parse2(input.clone()).unwrap();
        let config = process_attributes(&mut item).unwrap();
        assert_eq!(config[KEY_CATEGORY].to_string(), quote! {Some("integration")}.to_string());
        assert_eq!(
            config[KEY_MODIFIERS].to_string(),
            quote! {&["slow", "heavy", "type", "type", "match", "match"]}.to_string()
        );
        let expanded = patina_test2(input.clone()).to_string();
        assert!(expanded.contains(&quote! {category: Some("integration")}.to_string()));
        assert!(
            expanded.contains(&quote! {modifiers: &["slow", "heavy", "type", "type", "match", "match"]}.to_string())
        );
        let disabled = patina_test_feature_off(input).to_string();
        assert!(!disabled.contains("category"));
        assert!(!disabled.contains("modifier"));
    }

    #[test]
    fn test_metadata_names_are_lowercase() {
        let input = quote! {
            #[category(r#AuDit)]
            #[modifier(SLOW, HeAvY, Needs_Reboot)]
            fn my_test_case() -> Result { Ok(()) }
        };
        let mut item: ItemFn = syn::parse2(input.clone()).unwrap();
        let config = process_attributes(&mut item).unwrap();
        assert_eq!(config[KEY_CATEGORY].to_string(), quote! {Some("audit")}.to_string());
        assert_eq!(config[KEY_MODIFIERS].to_string(), quote! {&["slow", "heavy", "needs_reboot"]}.to_string());
        let expanded = patina_test2(input.clone()).to_string();
        assert!(expanded.contains(&quote! {category: Some("audit")}.to_string()));
        assert!(expanded.contains(&quote! {modifiers: &["slow", "heavy", "needs_reboot"]}.to_string()));
        let disabled = patina_test_feature_off(input).to_string();
        assert!(!disabled.contains("category"));
        assert!(!disabled.contains("modifier"));
    }

    #[test]
    fn test_metadata_names_reject_non_ascii_identifiers() {
        for attributes in [
            quote! { #[category(İ)] },
            quote! { #[category(r#café)] },
            quote! { #[modifier(İ)] },
            quote! { #[modifier(slow, café)] },
        ] {
            let input = quote! { #attributes fn my_test_case() -> Result { Ok(()) } };
            for expanded in [patina_test2(input.clone()), patina_test_feature_off(input)] {
                let output = expanded.to_string();
                assert!(output.contains("compile_error"));
                assert!(output.contains("Category and modifier names must be ASCII identifiers"));
            }
        }
    }

    #[test]
    fn test_invalid_metadata_attributes() {
        let invalid = [
            quote! { #[category(first)] #[category(second)] },
            quote! { #[category(first, second)] },
            quote! { #[category()] },
            quote! { #[category("")] },
            quote! { #[category("integration")] },
            quote! { #[category("custom category")] },
            quote! { #[category(needs-reboot)] },
            quote! { #[category(foo::bar)] },
            quote! { #[category(123)] },
            quote! { #[category] },
            quote! { #[modifier()] },
            quote! { #[modifier("")] },
            quote! { #[modifier(valid, "")] },
            quote! { #[modifier("slow")] },
            quote! { #[modifier("needs reboot")] },
            quote! { #[modifier("needs-reboot")] },
            quote! { #[modifier(needs-reboot)] },
            quote! { #[modifier(123)] },
            quote! { #[modifier] },
        ];
        for attributes in invalid {
            let input = quote! { #attributes fn my_test_case() -> Result { Ok(()) } };
            assert!(patina_test2(input.clone()).to_string().contains("compile_error"));
            assert!(patina_test_feature_off(input).to_string().contains("compile_error"));
        }
    }

    #[test]
    fn test_attribute_errors_are_combined() {
        let input = quote! {
            #[category()]
            #[category(integration)]
            #[modifier()]
            #[modifier("slow")]
            #[on(unsupported = 1)]
            #[requires(service = MyService)]
            #[requires(component = MyComponent)]
            fn my_test_case() -> Result { Ok(()) }
        };
        let mut item: ItemFn = syn::parse2(input.clone()).unwrap();
        let error = process_attributes(&mut item).unwrap_err();
        let errors: Vec<_> = error.into_iter().map(|error| error.to_string()).collect();
        assert_eq!(
            errors,
            [
                "unexpected end of input, expected ident",
                "Only one category is allowed",
                "Expected at least one modifier identifier",
                "expected ident",
                "Unsupported attribute key. See patina_test::__private_api::TestTrigger for supported keys.",
                "Only the `component` requirement is supported.",
                "Only one #[requires(component = ComponentType)] attribute is supported.",
            ]
        );
        for expanded in [patina_test2(input.clone()), patina_test_feature_off(input)] {
            let output = expanded.to_string();
            assert_eq!(output.matches("compile_error").count(), errors.len());
            for error in &errors {
                assert!(output.contains(error), "missing diagnostic: {error}");
            }
        }
    }

    #[test]
    fn test_duplicate_malformed_category_reports_both_errors() {
        let input = quote! {
            #[category(integration)]
            #[category()]
            fn my_test_case() -> Result { Ok(()) }
        };
        let mut item: ItemFn = syn::parse2(input).unwrap();
        let errors: Vec<_> = process_attributes(&mut item).unwrap_err().into_iter().map(|e| e.to_string()).collect();
        assert_eq!(errors, ["Only one category is allowed", "unexpected end of input, expected ident"]);
    }

    #[test]
    fn test_handle_feature_off() {
        let stream = quote! {
            fn my_test_case(&interface: &dyn DxeComponentInterface) -> Result {
                assert!(true);
            }
        };

        let expanded = handle_feature_off(syn::parse2(stream).unwrap());

        let expected = quote! {
            #[allow(dead_code)]
            fn my_test_case(&interface: &dyn DxeComponentInterface) -> Result {
                assert!(true);
            }
        };

        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn patina_test2_bad_attributes() {
        let stream = quote! {
            #[patina_test]
            #[on(bad_thing)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream);
        let expected = quote! {
            ::core::compile_error ! { "Unsupported attribute key. See patina_test::__private_api::TestTrigger for supported keys." }
        };
        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn patina_test2_good() {
        let stream = quote! {
            #[patina_test]
            #[should_fail = "Expected Error"]
            #[skip]
            #[on(event = patina::guids::EVENT_GROUP_END_OF_DXE)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let expanded = patina_test2(stream);
        let expected = quote! {
            #[patina_test::linkme::distributed_slice(patina_test::__private_api::TEST_CASES)]
            #[linkme(crate = patina_test::linkme)]
            #[allow(non_upper_case_globals)]
            static __my_test_case_TestCase: patina_test::__private_api::TestCase =
            patina_test::__private_api::TestCase {
                name: concat!(module_path!(), "::", stringify!(my_test_case)),
                category: None,
                modifiers: &[],
                component_id: None,
                triggers: &[patina_test::__private_api::TestTrigger::Event(patina::guids::EVENT_GROUP_END_OF_DXE)],
                skip: true,
                should_fail: true,
                fail_msg: Some("Expected Error"),
                func: |storage| patina_test::__private_api::FunctionTest::new(my_test_case).run(storage.into()),
            };
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn test_multiple_triggers_works() {
        let stream = quote! {
            #[patina_test]
            #[should_fail = "Expected Error"]
            #[skip]
            #[on(event = patina::guids::EVENT_GROUP_END_OF_DXE)]
            #[on(timer = 1000000)]
            #[on(event = patina::guids::EVENT_GROUP_READY_TO_BOOT)]
            fn my_test_case() -> Result {
                assert!(true);
            }
        };
        let expanded = patina_test2(stream);

        let expected = quote! {
            #[patina_test::linkme::distributed_slice(patina_test::__private_api::TEST_CASES)]
            #[linkme(crate = patina_test::linkme)]
            #[allow(non_upper_case_globals)]
            static __my_test_case_TestCase: patina_test::__private_api::TestCase =
            patina_test::__private_api::TestCase {
                name: concat!(module_path!(), "::", stringify!(my_test_case)),
                category: None,
                modifiers: &[],
                component_id: None,
                triggers: &[
                    patina_test::__private_api::TestTrigger::Event(patina::guids::EVENT_GROUP_END_OF_DXE),
                    patina_test::__private_api::TestTrigger::Timer(1000000),
                    patina_test::__private_api::TestTrigger::Event(patina::guids::EVENT_GROUP_READY_TO_BOOT)
                ],
                skip: true,
                should_fail: true,
                fail_msg: Some("Expected Error"),
                func: |storage| patina_test::__private_api::FunctionTest::new(my_test_case).run(storage.into()),
            };
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        assert_eq!(expanded.to_string(), expected.to_string());
    }

    #[test]
    fn test_generate_expanded_test_case() {
        let quoted_fn = quote! {
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        let item = syn::parse2::<ItemFn>(quoted_fn).unwrap();

        let mut config = HashMap::new();
        config.insert(KEY_SHOULD_FAIL, quote! {true});
        config.insert(KEY_FAIL_MSG, quote! {Some("Expected Error")});
        config.insert(KEY_SKIP, quote! {false});
        config.insert(KEY_TRIGGER, quote! { patina_test::__private_api::TestTrigger::Manual });
        config.insert(KEY_CATEGORY, quote! {None});
        config.insert(KEY_MODIFIERS, quote! {&[]});
        config.insert(KEY_COMPONENT_ID, quote! {None});

        let expanded = generate_expanded_test_case(&item, &config);

        let expected = quote! {
            #[patina_test::linkme::distributed_slice(patina_test::__private_api::TEST_CASES)]
            #[linkme(crate = patina_test::linkme)]
            #[allow(non_upper_case_globals)]
            static __my_test_case_TestCase: patina_test::__private_api::TestCase =
            patina_test::__private_api::TestCase {
                name: concat!(module_path!(), "::", stringify!(my_test_case)),
                category: None,
                modifiers: &[],
                component_id: None,
                triggers: patina_test::__private_api::TestTrigger::Manual,
                skip: false,
                should_fail: true,
                fail_msg: Some("Expected Error"),
                func: |storage| patina_test::__private_api::FunctionTest::new(my_test_case).run(storage.into()),
            };
            fn my_test_case() -> Result {
                assert!(true);
            }
        };

        assert_eq!(expanded.to_string(), expected.to_string());
    }
}
