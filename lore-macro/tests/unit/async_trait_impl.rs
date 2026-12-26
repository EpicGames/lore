// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The forms of impl that `lore_macro::async_trait_impl` accepts and refuses. Each refused form is
//! paired with the accepted form it differs from, so a refusal comes from the form under test.

use proc_macro2::TokenStream;
use quote::quote;
use syn::Attribute;
use syn::FnArg;
use syn::ImplItem;
use syn::Item;
use syn::ItemImpl;
use syn::Pat;

use crate::async_trait_impl_expansion::async_trait_impl;

/// Expands an impl of `Tally` for `Counter` that holds the method `method`.
fn expand_method(method: TokenStream) -> syn::Result<TokenStream> {
    async_trait_impl(
        TokenStream::new(),
        quote! {
            impl Tally for Counter {
                #method
            }
        },
    )
}

#[test]
fn accepts_a_method_with_a_receiver_and_named_and_wild_arguments() {
    let expanded = expand_method(quote! {
        async fn add(&self, by: usize, mut into: Vec<usize>, _: Guard, name: &str) -> usize {
            into.push(by);
            by
        }
    });
    assert!(expanded.is_ok());
}

#[test]
fn refuses_attribute_arguments() {
    let item = quote! {
        impl Tally for Counter {
            async fn total(&self) -> usize { 0 }
        }
    };
    assert!(async_trait_impl(TokenStream::new(), item.clone()).is_ok());
    assert!(async_trait_impl(quote!(Send), item).is_err());
}

#[test]
fn refuses_an_inherent_impl() {
    let method = quote!(
        async fn total(&self) -> usize {
            0
        }
    );
    assert!(
        async_trait_impl(
            TokenStream::new(),
            quote!(impl Tally for Counter { #method })
        )
        .is_ok()
    );
    assert!(async_trait_impl(TokenStream::new(), quote!(impl Counter { #method })).is_err());
}

#[test]
fn refuses_a_generic_method() {
    assert!(
        expand_method(quote!(
            async fn total(&self, by: usize) -> usize {
                by
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn total<T: Send>(&self, by: T) -> usize {
                0
            }
        ))
        .is_err()
    );
    assert!(
        expand_method(quote!(
            async fn total<'a>(&self, by: &'a str) -> usize {
                0
            }
        ))
        .is_err()
    );
}

#[test]
fn refuses_an_impl_trait_argument() {
    assert!(
        expand_method(quote!(
            async fn total(&self, by: Vec<usize>) -> usize {
                0
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn total(&self, by: impl Iterator<Item = usize> + Send) -> usize {
                0
            }
        ))
        .is_err()
    );
    assert!(
        expand_method(quote!(
            async fn total(&self, by: Vec<impl Send>) -> usize {
                0
            }
        ))
        .is_err()
    );
}

#[test]
fn refuses_an_impl_trait_return_type() {
    assert!(
        expand_method(quote!(
            async fn items(&self) -> Vec<u32> {
                vec![1]
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn items(&self) -> impl Iterator<Item = u32> {
                std::iter::once(1)
            }
        ))
        .is_err()
    );
    assert!(
        expand_method(quote!(
            async fn items(&self) -> Option<impl Send> {
                None::<u32>
            }
        ))
        .is_err()
    );
}

#[test]
fn refuses_an_argument_pattern_other_than_an_identifier_or_wild() {
    assert!(
        expand_method(quote!(
            async fn total(&self, pair: (usize, usize)) -> usize {
                0
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn total(&self, (a, b): (usize, usize)) -> usize {
                a + b
            }
        ))
        .is_err()
    );
    assert!(
        expand_method(quote!(
            async fn total(&self, ref by: usize) -> usize {
                *by
            }
        ))
        .is_err()
    );
    assert!(
        expand_method(quote!(
            async fn total(&self, by @ 0..=9: usize) -> usize {
                by
            }
        ))
        .is_err()
    );
}

#[test]
fn accepts_instrument_that_names_its_span() {
    for instrument in [
        quote!(#[tracing::instrument(name = "Tally::total", skip_all)]),
        quote!(#[instrument(skip(self), name = "Tally::total")]),
        quote!(#[instrument(level = "debug", skip(name), fields(name = %name), name = "Tally::total")]),
    ] {
        let expanded = expand_method(quote! {
            #instrument
            async fn total(&self, name: &str) -> usize { 0 }
        });
        assert!(expanded.is_ok(), "refused {instrument}");
    }
}

#[test]
fn refuses_instrument_whose_span_would_take_the_boxing_functions_name() {
    for instrument in [
        quote!(#[tracing::instrument]),
        quote!(#[instrument(skip_all)]),
        quote!(#[instrument(skip(name))]),
        quote!(#[instrument(fields(name = %name))]),
        quote!(#[instrument(skip(self), fields(name = "Tally::total"))]),
        quote!(#[instrument(skip_all, parent = name)]),
        quote!(#[instrument(skip_all, follows_from = name)]),
    ] {
        let expanded = expand_method(quote! {
            #instrument
            async fn total(&self, name: &str) -> usize { 0 }
        });
        assert!(expanded.is_err(), "accepted {instrument}");
    }
}

#[test]
fn refuses_an_impl_with_generic_parameters_or_where_clauses() {
    let method = quote!(
        async fn total(&self) -> usize {
            0
        }
    );
    let expand = |item: TokenStream| async_trait_impl(TokenStream::new(), item);
    assert!(expand(quote!(impl Tally for Counter { #method })).is_ok());
    assert!(expand(quote!(impl<'a> Tally for Counter<'a> { #method })).is_err());
    assert!(expand(quote!(impl Tally for Counter<'static> { #method })).is_ok());
    assert!(expand(quote!(impl Tally for Counter<'_> { #method })).is_err());
    assert!(expand(quote!(impl Tally for &Counter { #method })).is_err());
    assert!(expand(quote!(impl Tally<'_> for Counter { #method })).is_err());
    assert!(expand(quote!(impl<X: Send + Sync> Tally for Counter<X> { #method })).is_err());
    assert!(expand(quote!(impl<const N: usize> Tally for Counter<N> { #method })).is_err());
    assert!(expand(quote!(impl Tally for Counter where Self: Send { #method })).is_err());
}

#[test]
fn refuses_an_attribute_on_an_argument() {
    assert!(
        expand_method(quote!(
            async fn total(&self, by: usize) -> usize {
                by
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn total(&self, #[cfg(unix)] by: usize) -> usize {
                0
            }
        ))
        .is_err()
    );
}

#[test]
fn accepts_a_raw_identifier_in_the_trait_path() {
    let item = quote! {
        impl r#async::Tally for Counter {
            async fn total(&self) -> usize { 0 }
        }
    };
    assert!(async_trait_impl(TokenStream::new(), item).is_ok());
}

/// The names of the attributes in `attrs`, by the last segment of each path.
fn names(attrs: &[Attribute]) -> Vec<String> {
    attrs
        .iter()
        .map(|attr| attr.path().segments.last().unwrap().ident.to_string())
        .collect()
}

/// The attributes of the inherent impl and of the trait impl, then those of the inherent `fn` and
/// of the trait method, in the expansion of an impl that holds one method.
fn placed(item: TokenStream) -> [Vec<String>; 4] {
    let file: syn::File = syn::parse2(async_trait_impl(TokenStream::new(), item).unwrap()).unwrap();
    let impls: Vec<&ItemImpl> = file
        .items
        .iter()
        .map(|item| match item {
            Item::Impl(item) => item,
            other => panic!("expanded to an item other than an impl: {}", quote!(#other)),
        })
        .collect();
    let [inherent, trait_impl] = impls.as_slice() else {
        panic!("expanded to {} impls", impls.len());
    };
    let only_fn = |item: &ItemImpl| match item.items.as_slice() {
        [ImplItem::Fn(method)] => names(&method.attrs),
        _ => panic!("an impl holds other than one fn"),
    };
    assert!(inherent.trait_.is_none() && trait_impl.trait_.is_some());
    [
        names(&inherent.attrs),
        names(&trait_impl.attrs),
        only_fn(inherent),
        only_fn(trait_impl),
    ]
}

#[test]
fn places_each_attribute_where_async_trait_leaves_it() {
    let [inherent_impl, trait_impl, inherent_fn, trait_method] = placed(quote! {
        #[cfg(unix)]
        #[allow(dead_code)]
        #[doc = "impl"]
        impl Tally for Counter {
            /// Method.
            #[cfg(unix)]
            #[warn(unused_mut)]
            #[expect(unused_variables)]
            #[tracing::instrument(name = "Tally::total", skip_all)]
            #[inline]
            async fn total(&self, by: usize) -> usize { 0 }
        }
    });
    assert_eq!(inherent_impl, ["cfg", "allow"]);
    assert_eq!(trait_impl, ["cfg", "allow", "doc"]);
    assert!(
        ["cfg", "warn", "expect", "instrument"]
            .iter()
            .all(|name| inherent_fn.contains(&name.to_string()))
    );
    assert!(!inherent_fn.iter().any(|name| name == "inline"));
    assert!(
        ["cfg", "warn", "doc", "inline"]
            .iter()
            .all(|name| trait_method.contains(&name.to_string()))
    );
    assert!(
        !trait_method
            .iter()
            .any(|name| name == "expect" || name == "instrument")
    );
}

#[test]
fn leaves_self_alone_in_an_item_declared_in_the_body() {
    let expanded = expand_method(quote! {
        async fn total(&self, by: Self::Unit) -> Self::Unit {
            struct Local;
            impl Other for Local {
                type Out = usize;
                fn out() -> Self::Out { 3 }
            }
            by
        }
    })
    .unwrap()
    .to_string();
    assert!(expanded.contains(&quote!(fn out() -> Self::Out).to_string()));
    assert!(expanded.contains(&quote!(by: <Self as Tally>::Unit).to_string()));
}

#[test]
fn places_a_cfg_attr_of_lint_levels_and_forbid_on_both_functions() {
    let [_, _, inherent_fn, trait_method] = placed(quote! {
        impl Tally for Counter {
            #[cfg_attr(unix, allow(unused_variables), warn(unused_mut))]
            #[forbid(unsafe_code)]
            async fn total(&self, by: usize) -> usize { 0 }
        }
    });
    for function in [inherent_fn, trait_method] {
        assert!(function.contains(&"cfg_attr".to_string()));
        assert!(function.contains(&"forbid".to_string()));
    }
}

#[test]
fn refuses_a_cfg_attr_that_applies_other_than_lint_levels() {
    assert!(
        expand_method(quote! {
            #[cfg_attr(unix, allow(unused_variables))]
            async fn total(&self, by: usize) -> usize { 0 }
        })
        .is_ok()
    );
    assert!(
        expand_method(quote! {
            #[cfg_attr(unix, inline)]
            async fn total(&self, by: usize) -> usize { 0 }
        })
        .is_err()
    );
    assert!(
        expand_method(quote! {
            #[cfg_attr(unix, tracing::instrument(skip_all))]
            async fn total(&self, by: usize) -> usize { 0 }
        })
        .is_err()
    );
}

#[test]
fn refuses_an_unsafe_method() {
    assert!(
        expand_method(quote!(
            async fn read(&self) -> u8 {
                0
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async unsafe fn read(&self) -> u8 {
                0
            }
        ))
        .is_err()
    );
}

/// The names the parameters of the inherent `fn` and of the trait method bind, receivers left out,
/// in the expansion of an impl that holds the one method `method`.
fn parameter_names(method: TokenStream) -> [Vec<String>; 2] {
    let file: syn::File = syn::parse2(expand_method(method).unwrap()).unwrap();
    let names = |item: &Item| match item {
        Item::Impl(item) => match item.items.as_slice() {
            [ImplItem::Fn(method)] => method
                .sig
                .inputs
                .iter()
                .filter_map(|input| match input {
                    FnArg::Typed(arg) => match &*arg.pat {
                        Pat::Ident(pat) => Some(pat.ident.to_string()),
                        _ => None,
                    },
                    FnArg::Receiver(_) => None,
                })
                .collect(),
            _ => panic!("an impl holds other than one fn"),
        },
        other => panic!("expanded to an item other than an impl: {}", quote!(#other)),
    };
    let [inherent, trait_impl] = file.items.as_slice() else {
        panic!("expanded to {} items", file.items.len());
    };
    [names(inherent), names(trait_impl)]
}

#[test]
fn binds_each_argument_to_a_name_of_its_own() {
    for names in parameter_names(quote! {
        async fn total(&self, __arg2: u32, _: u32, __arg3_: u32, _: u32) -> u32 {
            __arg2 + __arg3_
        }
    }) {
        let mut distinct = names.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 4, "{names:?}");
    }
}

#[test]
fn refuses_a_borrowed_return_beside_a_borrowed_argument() {
    assert!(
        expand_method(quote!(
            async fn label(&self) -> &str {
                &self.0
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn label(&self, hint: String) -> &str {
                &self.0
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn label(&self, hint: &str) -> String {
                hint.into()
            }
        ))
        .is_ok()
    );
    assert!(
        expand_method(quote!(
            async fn label(&self, hint: &str) -> &str {
                &self.0
            }
        ))
        .is_err()
    );
    assert!(
        expand_method(quote!(
            async fn label(&self, hint: Hint<'_>) -> Label<'_> {
                todo!()
            }
        ))
        .is_err()
    );
}
