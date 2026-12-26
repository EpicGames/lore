// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod async_trait_impl;
mod erased_in_debug;
mod lore_args;
mod lore_command;
mod lore_instrument;
mod position_bitcode;
mod test_pub;
mod validate_text;
mod variant;
mod wire_schema;

use proc_macro::TokenStream;
use syn::DeriveInput;
use syn::parse_macro_input;

#[proc_macro_derive(VariantTypeSize)]
pub fn variant_type_size(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    variant::get_variant_type_sizes(&ast)
}

/// Derives bitcode's `Encode` and `Decode` for an enum whose variants each hold one value, as each
/// value's position among the variants followed by the value its variant holds, for fewer than
/// 2^32 variants, and `lore_base::wire_schema::WireSchema` for that encoding. The deriving crate
/// depends on `bitcode` and `lore-base`, and has a `test-util` feature.
#[proc_macro_derive(PositionBitcode)]
pub fn position_bitcode(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    position_bitcode::get_position_bitcode_impl(&ast)
}

#[proc_macro_derive(LoreArgs, attributes(handler, requires_service))]
pub fn lore_args(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    lore_args::get_lore_args_impl(&ast)
}

#[proc_macro_derive(ValidateText)]
pub fn validate_text(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    validate_text::get_validate_text_impl(&ast)
}

#[proc_macro_derive(LoreCommand)]
pub fn lore_command(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    lore_command::get_lore_command_impl(&ast)
}

/// Implements `lore_base::wire_schema::WireSchema` for a type that derives `bitcode::Encode` and
/// `bitcode::Decode`, so that a change to its encoding changes the schema a client and the service
/// compare.
///
/// The schema covers the order, names and schemas of the type's fields and variants, and leaves
/// out a field that `#[bitcode(skip)]` leaves out of the encoding. Each type parameter must
/// implement the trait. A type that holds itself, however indirectly, fails to compile, since its
/// schema would be defined by its own.
#[proc_macro_derive(WireSchema)]
pub fn wire_schema(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    wire_schema::get_wire_schema_impl(&ast)
}

/// Implements a trait declared with `#[async_trait]`, in place of `#[async_trait]` on the impl.
///
/// Each `async fn` gives the trait method the signature `#[async_trait]` gives it, and that method
/// returns the box of an inherent `fn` with one lifetime and no where-clauses, which holds the body
/// as `#[async_trait]` writes it: `Box::pin(async move { .. })`, each argument not passed by
/// reference moved into a local, and a `self` taken by value captured whether the body uses it or
/// not. The future is proved `Send` there. With `#[async_trait]` the proof is made under the trait
/// method's where-clauses, which keep the compiler from reusing what it proved for other functions,
/// so each method proves its whole future again. A call allocates one box, and its future holds at
/// most what it holds with `#[async_trait]`. The method's `cfg` and lint levels (`allow`, `warn`,
/// `deny`, `forbid`, and a `cfg_attr` of them) go on both functions, `instrument`, which must name
/// its span, and `expect` on the inherent one, and the others on the trait method, where
/// `#[async_trait]` leaves them. The impl's `cfg` and lint levels go on the inherent impl too.
///
/// The impl is for a type of the crate it's in, which an inherent impl needs, takes no generic
/// parameters, elides no lifetime in its header and takes no where-clauses. A method isn't `unsafe`, takes no generic parameters and no `impl Trait`
/// argument, returns no `impl Trait`, returns no type that elides a lifetime when an argument besides the receiver elides
/// one, its arguments' lifetimes are elided, each argument has no attribute and an identifier or
/// `_` as its pattern, and a `cfg_attr` on a method applies only lint levels. Every elided lifetime
/// of a method becomes the inherent function's one lifetime, so an argument whose type holds an
/// elided lifetime under an invariant one, such as `&mut Vec<&str>`, doesn't compile. Of two impls
/// on one type whose trait paths, as written, differ only in their generic arguments, one keeps
/// `#[async_trait]`, as the inherent functions' names would collide. A `Self::Name` in a method
/// becomes `<Self as Trait>::Name` for the impl's trait, but not inside the arguments of a macro
/// call, which the macro can't read. So a method names an associated type that a supertrait
/// declares as `<Self as Supertrait>::Name`, and one in a macro call's arguments as
/// `<Self as Trait>::Name`, or the impl keeps `#[async_trait]`.
#[proc_macro_attribute]
pub fn async_trait_impl(args: TokenStream, item: TokenStream) -> TokenStream {
    async_trait_impl::async_trait_impl(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro_attribute]
pub fn lore_instrument(args: TokenStream, item: TokenStream) -> TokenStream {
    lore_instrument::lore_instrument_impl(args, item)
}

/// Makes an item `pub` when its crate is built with the crate's own `test-util`
/// feature, for the crate's tests in `tests/`, and leaves it as written
/// otherwise. On a struct the fields become `pub` as well.
///
/// A crate using it declares a `test-util` feature and enables it from its own
/// dev-dependencies, so release builds never see the wider visibility. See
/// `docs/developing/code-standards/testing.md`.
#[proc_macro_attribute]
pub fn test_pub(args: TokenStream, item: TokenStream) -> TokenStream {
    test_pub::test_pub_impl(args, item)
}

/// Writes a function that returns another function's future once, for both kinds of build: where
/// debug assertions are on, it returns the future boxed, and where they are off, the function is
/// as written and returns the future as it is.
///
/// The function's name ends with `_boxed_in_debug`, it has no ABI, no type or const parameter
/// and no `impl Trait` argument, it returns `impl Future<Output = T>` with the bounds the box
/// keeps, a lifetime among them, such as `Send + 'a`, and its body is the one expression that
/// builds the future. See `docs/developing/code-standards/async-futures.md` §1.
#[proc_macro_attribute]
pub fn boxed_in_debug(args: TokenStream, item: TokenStream) -> TokenStream {
    erased_in_debug::boxed_in_debug(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Writes a function that returns another function's future once, for both kinds of build: where
/// debug assertions are on, it is `#[inline(never)]` and returns the future in a
/// `lore_base::stack_future::StackFuture` whose buffer is the size of the future it holds, and
/// where they are off, the function is as written, without its ABI, and returns the future as it
/// is.
///
/// The function's name ends with `_stacked_in_debug`, it has no type or const parameter and no
/// `impl Trait` argument, it returns `impl Future<Output = T>`, bound by `Send` and by the lifetime
/// the `StackFuture` keeps, such as `'a` or `'static`, and by nothing else, and its body is the one
/// expression that builds the future. The buffer is the returned size of the function the body
/// calls by its path, or of the function `returned_size_of = <path>` names. An `extern "C"` ABI is
/// kept where debug assertions are on. See `docs/developing/code-standards/async-futures.md` §1.
#[proc_macro_attribute]
pub fn stacked_in_debug(args: TokenStream, item: TokenStream) -> TokenStream {
    erased_in_debug::stacked_in_debug(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
