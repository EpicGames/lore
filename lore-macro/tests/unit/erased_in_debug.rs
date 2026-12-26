// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The expansions of `lore_macro::boxed_in_debug` and `lore_macro::stacked_in_debug`, and the
//! forms they refuse. Each refused form is paired with the accepted form it differs from, so a
//! refusal comes from the form under test.

use proc_macro2::TokenStream;
use quote::quote;

use crate::erased_in_debug_expansion::boxed_in_debug;
use crate::erased_in_debug_expansion::stacked_in_debug;

const BOXED_DOC: &str =
    "Boxes the future in a build with debug assertions, and returns it unboxed otherwise.";
const STACKED_DOC: &str = "Holds the future in a `StackFuture` in a build with debug assertions, \
                           and returns it as it is otherwise.";

/// Asserts that `expanded` is `expected`, item for item, each as syn prints it.
fn assert_expands_to(expanded: syn::Result<TokenStream>, expected: TokenStream) {
    let items = |tokens: TokenStream| {
        let file: syn::File = syn::parse2(tokens).expect("the tokens are items");
        quote!(#file).to_string()
    };
    let expanded = expanded.unwrap_or_else(|err| panic!("the form is refused: {err}"));
    assert_eq!(items(expanded), items(expected));
}

#[test]
fn boxes_the_future_with_debug_assertions_and_returns_it_as_written_without() {
    let expanded = boxed_in_debug(
        TokenStream::new(),
        quote! {
            /// Opens `path`.
            pub fn open_boxed_in_debug(
                path: &Path,
            ) -> impl Future<Output = Result<Opened, OpenError>> + Send + '_ {
                open(path)
            }
        },
    );
    assert_expands_to(
        expanded,
        quote! {
            #[cfg(debug_assertions)]
            /// Opens `path`.
            #[doc = ""]
            #[doc = #BOXED_DOC]
            pub fn open_boxed_in_debug(
                path: &Path,
            ) -> ::core::pin::Pin<
                ::std::boxed::Box<dyn Future<Output = Result<Opened, OpenError>> + Send + '_>
            > {
                ::std::boxed::Box::pin(open(path))
            }
            #[cfg(not(debug_assertions))]
            /// Opens `path`.
            #[doc = ""]
            #[doc = #BOXED_DOC]
            pub fn open_boxed_in_debug(
                path: &Path,
            ) -> impl Future<Output = Result<Opened, OpenError>> + Send + '_ {
                open(path)
            }
        },
    );
}

#[test]
fn stacks_the_future_with_debug_assertions_and_drops_the_abi_without() {
    let expanded = stacked_in_debug(
        TokenStream::new(),
        quote! {
            pub extern "C" fn tree_stacked_in_debug<'a>(
                repository: &'a Repository,
                depth: usize,
            ) -> impl Future<Output = Result<Tree, TreeError>> + Send + 'a {
                tree(repository, depth)
            }
        },
    );
    assert_expands_to(
        expanded,
        quote! {
            #[cfg(debug_assertions)]
            #[inline(never)]
            #[allow(improper_ctypes_definitions)]
            #[doc = ""]
            #[doc = #STACKED_DOC]
            pub extern "C" fn tree_stacked_in_debug<'a>(
                repository: &'a Repository,
                depth: usize,
            ) -> ::lore_base::stack_future::StackFuture<
                'a,
                Result<Tree, TreeError>,
                { ::lore_base::stack_future::returned_size(&tree) },
            > {
                ::lore_base::stack_future::StackFuture::new(tree(repository, depth))
            }
            #[cfg(not(debug_assertions))]
            #[doc = ""]
            #[doc = #STACKED_DOC]
            pub fn tree_stacked_in_debug<'a>(
                repository: &'a Repository,
                depth: usize,
            ) -> impl Future<Output = Result<Tree, TreeError>> + Send + 'a {
                tree(repository, depth)
            }
        },
    );
}

#[test]
fn stacks_a_static_future_in_the_buffer_returned_size_of_names() {
    let expanded = stacked_in_debug(
        quote!(returned_size_of = State::serialize),
        quote! {
            pub fn serialize_stacked_in_debug(
                self: Arc<Self>,
            ) -> impl Future<Output = Hash> + Send + 'static {
                self.serialize()
            }
        },
    );
    assert_expands_to(
        expanded,
        quote! {
            #[cfg(debug_assertions)]
            #[inline(never)]
            #[doc = ""]
            #[doc = #STACKED_DOC]
            pub fn serialize_stacked_in_debug(
                self: Arc<Self>,
            ) -> ::lore_base::stack_future::StackFuture<
                'static,
                Hash,
                { ::lore_base::stack_future::returned_size(&State::serialize) },
            > {
                ::lore_base::stack_future::StackFuture::new(self.serialize())
            }
            #[cfg(not(debug_assertions))]
            #[doc = ""]
            #[doc = #STACKED_DOC]
            pub fn serialize_stacked_in_debug(
                self: Arc<Self>,
            ) -> impl Future<Output = Hash> + Send + 'static {
                self.serialize()
            }
        },
    );
}

#[test]
fn refuses_a_name_without_the_suffix() {
    let form = |name: syn::Ident| {
        quote! {
            pub fn #name() -> impl Future<Output = ()> + Send + 'static {
                run()
            }
        }
    };
    let boxed: syn::Ident = syn::parse_quote!(run_boxed_in_debug);
    let stacked: syn::Ident = syn::parse_quote!(run_stacked_in_debug);
    let plain: syn::Ident = syn::parse_quote!(run_plain);
    assert!(boxed_in_debug(TokenStream::new(), form(boxed.clone())).is_ok());
    assert!(boxed_in_debug(TokenStream::new(), form(stacked.clone())).is_err());
    assert!(boxed_in_debug(TokenStream::new(), form(plain.clone())).is_err());
    assert!(stacked_in_debug(TokenStream::new(), form(stacked)).is_ok());
    assert!(stacked_in_debug(TokenStream::new(), form(boxed)).is_err());
    assert!(stacked_in_debug(TokenStream::new(), form(plain)).is_err());
}

#[test]
fn refuses_an_async_fn() {
    let plain = quote! {
        fn run_boxed_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    let async_fn = quote! {
        async fn run_boxed_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    assert!(boxed_in_debug(TokenStream::new(), plain).is_ok());
    assert!(boxed_in_debug(TokenStream::new(), async_fn).is_err());
}

#[test]
fn refuses_a_return_type_other_than_an_impl_future() {
    let accepted = quote! {
        fn run_boxed_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    let no_output = quote! {
        fn run_boxed_in_debug() -> impl Future + Send + 'static { run() }
    };
    let not_impl = quote! {
        fn run_boxed_in_debug() -> BoxFuture<'static, ()> { run() }
    };
    let nothing = quote! {
        fn run_boxed_in_debug() { run() }
    };
    assert!(boxed_in_debug(TokenStream::new(), accepted).is_ok());
    assert!(boxed_in_debug(TokenStream::new(), no_output).is_err());
    assert!(boxed_in_debug(TokenStream::new(), not_impl).is_err());
    assert!(boxed_in_debug(TokenStream::new(), nothing).is_err());
}

#[test]
fn refuses_a_body_of_more_than_one_expression() {
    let accepted = quote! {
        fn run_stacked_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    let statement = quote! {
        fn run_stacked_in_debug() -> impl Future<Output = ()> + Send + 'static { prepare(); run() }
    };
    let semicolon = quote! {
        fn run_stacked_in_debug() -> impl Future<Output = ()> + Send + 'static { run(); }
    };
    assert!(stacked_in_debug(TokenStream::new(), accepted).is_ok());
    assert!(stacked_in_debug(TokenStream::new(), statement).is_err());
    assert!(stacked_in_debug(TokenStream::new(), semicolon).is_err());
}

#[test]
fn refuses_arguments_or_an_abi_on_a_boxed_form() {
    let accepted = quote! {
        fn run_boxed_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    let extern_c = quote! {
        extern "C" fn run_boxed_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    assert!(boxed_in_debug(TokenStream::new(), accepted.clone()).is_ok());
    assert!(boxed_in_debug(quote!(returned_size_of = run), accepted).is_err());
    assert!(boxed_in_debug(TokenStream::new(), extern_c).is_err());
}

#[test]
fn refuses_a_stacked_form_whose_buffer_no_function_sizes() {
    let method = quote! {
        fn run_stacked_in_debug(self: Arc<Self>) -> impl Future<Output = ()> + Send + 'static { self.run() }
    };
    assert!(stacked_in_debug(quote!(returned_size_of = Runner::run), method.clone()).is_ok());
    assert!(stacked_in_debug(TokenStream::new(), method.clone()).is_err());
    assert!(stacked_in_debug(quote!(size_of = Runner::run), method).is_err());
}

#[test]
fn refuses_a_type_or_const_parameter_or_an_impl_trait_argument() {
    let lifetime = quote! {
        fn run_stacked_in_debug<'a>(name: &'a str) -> impl Future<Output = ()> + Send + 'a {
            run(name)
        }
    };
    let type_parameter = quote! {
        fn run_stacked_in_debug<T: Send>(value: T) -> impl Future<Output = ()> + Send + 'static {
            run(value)
        }
    };
    let const_parameter = quote! {
        fn run_stacked_in_debug<const N: usize>() -> impl Future<Output = ()> + Send + 'static {
            run()
        }
    };
    assert!(stacked_in_debug(TokenStream::new(), lifetime).is_ok());
    assert!(stacked_in_debug(TokenStream::new(), type_parameter.clone()).is_err());
    assert!(stacked_in_debug(TokenStream::new(), const_parameter).is_err());
    let impl_argument = quote! {
        fn run_stacked_in_debug(name: impl AsRef<str>) -> impl Future<Output = ()> + Send + 'static {
            run(name)
        }
    };
    let nested_impl_argument = quote! {
        fn run_stacked_in_debug(report: &mut impl FnMut(&str)) -> impl Future<Output = ()> + Send + 'static {
            run(report)
        }
    };
    assert!(stacked_in_debug(TokenStream::new(), impl_argument).is_err());
    assert!(stacked_in_debug(TokenStream::new(), nested_impl_argument).is_err());
    let boxed = quote! {
        fn run_boxed_in_debug<T: Send>(value: T) -> impl Future<Output = ()> + Send + 'static {
            run(value)
        }
    };
    assert!(boxed_in_debug(TokenStream::new(), boxed).is_err());
}

#[test]
fn refuses_a_future_bound_by_no_lifetime() {
    let static_bound = quote! {
        fn run_boxed_in_debug(repository: Arc<Repository>) -> impl Future<Output = ()> + Send + 'static {
            run(repository)
        }
    };
    let no_lifetime = quote! {
        fn run_boxed_in_debug(repository: Arc<Repository>) -> impl Future<Output = ()> + Send {
            run(repository)
        }
    };
    assert!(boxed_in_debug(TokenStream::new(), static_bound).is_ok());
    assert!(boxed_in_debug(TokenStream::new(), no_lifetime.clone()).is_err());
    let stacked = quote! {
        fn run_stacked_in_debug(repository: Arc<Repository>) -> impl Future<Output = ()> + Send {
            run(repository)
        }
    };
    assert!(stacked_in_debug(TokenStream::new(), stacked).is_err());
}

#[test]
fn refuses_a_stacked_bound_the_stack_future_does_not_keep() {
    let send = quote! {
        fn run_stacked_in_debug() -> impl Future<Output = ()> + Send + 'static { run() }
    };
    let sync = quote! {
        fn run_stacked_in_debug() -> impl Future<Output = ()> + Send + Sync + 'static { run() }
    };
    let unpin = quote! {
        fn run_stacked_in_debug() -> impl Future<Output = ()> + Send + Unpin + 'static { run() }
    };
    assert!(stacked_in_debug(TokenStream::new(), send).is_ok());
    assert!(stacked_in_debug(TokenStream::new(), sync).is_err());
    assert!(stacked_in_debug(TokenStream::new(), unpin).is_err());
}

#[test]
fn refuses_a_second_lifetime_on_a_stacked_future() {
    let one = quote! {
        fn run_stacked_in_debug<'a>(x: &'a u8) -> impl Future<Output = ()> + Send + 'a { run(x) }
    };
    let two = quote! {
        fn run_stacked_in_debug<'a>(x: &'a u8) -> impl Future<Output = ()> + Send + 'a + 'static {
            run(x)
        }
    };
    assert!(stacked_in_debug(TokenStream::new(), one).is_ok());
    assert!(stacked_in_debug(TokenStream::new(), two).is_err());
}
