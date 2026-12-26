// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use proc_macro2::TokenStream;
use quote::quote;
use syn::Expr;
use syn::GenericArgument;
use syn::ItemFn;
use syn::Lifetime;
use syn::PathArguments;
use syn::ReturnType;
use syn::Stmt;
use syn::Type;
use syn::TypeParamBound;
use syn::parse::Parse;
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::token::Plus;

/// The parts of a form that its two versions share: the function as written, the bounds of its
/// returned `impl Future`, the lifetime among them, the future's output type, and the expression
/// that builds the future.
struct Form {
    function: ItemFn,
    bounds: Punctuated<TypeParamBound, Plus>,
    lifetime: Lifetime,
    output: Type,
    future: Expr,
}

impl Form {
    /// Parses `item` as a form whose name ends with `suffix`. A type or const parameter, or an
    /// `impl Trait` argument, would compile its future again in each caller, and a future bound by
    /// no lifetime would capture other lifetimes without debug assertions than with them.
    fn parse(item: TokenStream, suffix: &str, attribute: &str) -> syn::Result<Self> {
        let function: ItemFn = syn::parse2(item)?;
        let name = function.sig.ident.to_string();
        if !name.ends_with(suffix) {
            return Err(syn::Error::new_spanned(
                &function.sig.ident,
                format!("a function with `#[{attribute}]` has a name that ends with `{suffix}`"),
            ));
        }
        if let Some(parameter) = function
            .sig
            .generics
            .params
            .iter()
            .find(|parameter| !matches!(parameter, syn::GenericParam::Lifetime(_)))
        {
            return Err(syn::Error::new_spanned(
                parameter,
                format!("a function with `#[{attribute}]` has no type or const parameter"),
            ));
        }
        if let Some(argument) = function.sig.inputs.iter().find(|argument| match argument {
            syn::FnArg::Typed(typed) => names_impl_trait(quote!(#typed).into_iter()),
            syn::FnArg::Receiver(_) => false,
        }) {
            return Err(syn::Error::new_spanned(
                argument,
                format!("a function with `#[{attribute}]` has no `impl Trait` argument"),
            ));
        }
        if function.sig.asyncness.is_some() {
            return Err(syn::Error::new_spanned(
                function.sig.asyncness,
                format!("a function with `#[{attribute}]` is a plain `fn` that returns its future"),
            ));
        }
        let ReturnType::Type(_, returned) = &function.sig.output else {
            return Err(syn::Error::new_spanned(
                &function.sig,
                format!("a function with `#[{attribute}]` returns `impl Future<Output = T>`"),
            ));
        };
        let Type::ImplTrait(returned) = returned.as_ref() else {
            return Err(syn::Error::new_spanned(
                returned,
                format!("a function with `#[{attribute}]` returns `impl Future<Output = T>`"),
            ));
        };
        let bounds = returned.bounds.clone();
        let lifetime = bounds
            .iter()
            .find_map(|bound| match bound {
                TypeParamBound::Lifetime(lifetime) => Some(lifetime.clone()),
                _ => None,
            })
            .ok_or_else(|| {
                syn::Error::new_spanned(
                    &bounds,
                    format!(
                        "a function with `#[{attribute}]` bounds its future by a lifetime, such as \
                         `'a` or `'static`"
                    ),
                )
            })?;
        let output = future_output(&bounds).ok_or_else(|| {
            syn::Error::new_spanned(
                &bounds,
                format!("a function with `#[{attribute}]` returns `impl Future<Output = T>`"),
            )
        })?;
        let future = match function.block.stmts.as_slice() {
            [Stmt::Expr(expr, None)] => expr.clone(),
            _ => {
                return Err(syn::Error::new_spanned(
                    &function.block,
                    format!(
                        "the body of a function with `#[{attribute}]` is the one expression that \
                         builds its future"
                    ),
                ));
            }
        };
        Ok(Self {
            function,
            bounds,
            lifetime,
            output,
            future,
        })
    }

    /// The function as written, without its ABI, for a build without debug assertions.
    fn plain(&self) -> ItemFn {
        let mut plain = self.function.clone();
        plain.sig.abi = None;
        plain
    }
}

/// Whether `tokens` name `impl Trait`, at any depth.
fn names_impl_trait(tokens: impl Iterator<Item = proc_macro2::TokenTree>) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Ident(ident) => ident == "impl",
        proc_macro2::TokenTree::Group(group) => names_impl_trait(group.stream().into_iter()),
        _ => false,
    })
}

/// Whether a `StackFuture` keeps `bound`: `Future<Output = T>`, `Send` or a lifetime.
fn kept_by_stack_future(bound: &TypeParamBound) -> bool {
    match bound {
        TypeParamBound::Lifetime(_) => true,
        TypeParamBound::Trait(bound) => bound
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "Future" || segment.ident == "Send"),
        _ => false,
    }
}

/// Appends the paragraph `doc` to the documentation of `function`.
fn append_doc(function: &mut ItemFn, doc: &str) {
    function.attrs.push(syn::parse_quote!(#[doc = ""]));
    function.attrs.push(syn::parse_quote!(#[doc = #doc]));
}

/// The type `T` of the `Future<Output = T>` among `bounds`.
fn future_output(bounds: &Punctuated<TypeParamBound, Plus>) -> Option<Type> {
    bounds.iter().find_map(|bound| {
        let TypeParamBound::Trait(bound) = bound else {
            return None;
        };
        let segment = bound.path.segments.last()?;
        if segment.ident != "Future" {
            return None;
        }
        let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
            return None;
        };
        arguments.args.iter().find_map(|argument| match argument {
            GenericArgument::AssocType(assoc) if assoc.ident == "Output" => Some(assoc.ty.clone()),
            _ => None,
        })
    })
}

/// Expands `#[boxed_in_debug]`: the function as written where debug assertions are off, and the
/// same function returning its future in a `Pin<Box<dyn ...>>` of the same bounds where they are
/// on.
///
/// # Errors
///
/// Where `args` isn't empty, or `item` isn't a plain `fn` named `*_boxed_in_debug`, with no ABI,
/// no type or const parameter and no `impl Trait` argument, that returns
/// `impl Future<Output = T>` bound by a lifetime from a body of one expression.
pub fn boxed_in_debug(args: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    if !args.is_empty() {
        return Err(syn::Error::new_spanned(
            args,
            "`boxed_in_debug` takes no arguments",
        ));
    }
    let form = Form::parse(item, "_boxed_in_debug", "boxed_in_debug")?;
    if let Some(abi) = &form.function.sig.abi {
        return Err(syn::Error::new_spanned(
            abi,
            "a function with `#[boxed_in_debug]` has no ABI",
        ));
    }
    let mut plain = form.plain();
    let mut boxed = form.function.clone();
    let doc =
        "Boxes the future in a build with debug assertions, and returns it unboxed otherwise.";
    append_doc(&mut plain, doc);
    append_doc(&mut boxed, doc);
    let bounds = &form.bounds;
    boxed.sig.output = syn::parse_quote! {
        -> ::core::pin::Pin<::std::boxed::Box<dyn #bounds>>
    };
    let future = &form.future;
    *boxed.block = syn::parse_quote!({ ::std::boxed::Box::pin(#future) });
    Ok(quote! {
        #[cfg(debug_assertions)]
        #boxed
        #[cfg(not(debug_assertions))]
        #plain
    })
}

/// The arguments of `#[stacked_in_debug]`: `returned_size_of = <function>`, the function whose
/// returned size sizes the buffer, where the body doesn't call that function by its path.
struct StackedArgs {
    returned_size_of: Option<syn::Path>,
}

impl Parse for StackedArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.is_empty() {
            return Ok(Self {
                returned_size_of: None,
            });
        }
        let ident: syn::Ident = input.parse()?;
        if ident != "returned_size_of" {
            return Err(syn::Error::new(ident.span(), "expected `returned_size_of`"));
        }
        let _eq: syn::Token![=] = input.parse()?;
        let path = input.parse()?;
        Ok(Self {
            returned_size_of: Some(path),
        })
    }
}

/// Expands `#[stacked_in_debug]`: the function as written, without its ABI, where debug
/// assertions are off, and where they are on, the same function, `#[inline(never)]`, returning its
/// future in a `lore_base::stack_future::StackFuture` whose buffer is the returned size of the
/// function the body calls, or of the function `returned_size_of` names.
///
/// # Errors
///
/// Where `args` isn't empty or `returned_size_of = <path>`, or `item` isn't a plain `fn` named
/// `*_stacked_in_debug`, with no type or const parameter and no `impl Trait` argument, that returns
/// `impl Future<Output = T>` bound by one lifetime, and by `Send` and nothing else, from a body of
/// one expression, and where no argument names the function and the body is not a call of a function by
/// its path.
pub fn stacked_in_debug(args: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let args: StackedArgs = syn::parse2(args)?;
    let form = Form::parse(item, "_stacked_in_debug", "stacked_in_debug")?;
    if let Some(bound) = form
        .bounds
        .iter()
        .find(|bound| !kept_by_stack_future(bound))
    {
        return Err(syn::Error::new_spanned(
            bound,
            "a function with `#[stacked_in_debug]` bounds its future by `Future`, `Send` and a \
             lifetime only, which a `StackFuture` keeps",
        ));
    }
    if let Some(second) = form
        .bounds
        .iter()
        .filter(|bound| matches!(bound, TypeParamBound::Lifetime(_)))
        .nth(1)
    {
        return Err(syn::Error::new_spanned(
            second,
            "a function with `#[stacked_in_debug]` bounds its future by one lifetime, the one a \
             `StackFuture` keeps",
        ));
    }
    let sized_by = match (args.returned_size_of, &form.future) {
        (Some(path), _) => path,
        (None, Expr::Call(call)) => match call.func.as_ref() {
            Expr::Path(path) => path.path.clone(),
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "name the function that sizes the buffer with `returned_size_of = <path>`",
                ));
            }
        },
        (None, other) => {
            return Err(syn::Error::new_spanned(
                other,
                "name the function that sizes the buffer with `returned_size_of = <path>`",
            ));
        }
    };
    let mut plain = form.plain();
    let mut stacked = form.function.clone();
    let doc = "Holds the future in a `StackFuture` in a build with debug assertions, and returns it \
               as it is otherwise.";
    append_doc(&mut plain, doc);
    append_doc(&mut stacked, doc);
    let lifetime = &form.lifetime;
    let output = &form.output;
    stacked.sig.output = syn::parse_quote! {
        -> ::lore_base::stack_future::StackFuture<
            #lifetime,
            #output,
            { ::lore_base::stack_future::returned_size(&#sized_by) },
        >
    };
    let future = &form.future;
    *stacked.block = syn::parse_quote!({ ::lore_base::stack_future::StackFuture::new(#future) });
    let improper_ctypes = stacked
        .sig
        .abi
        .is_some()
        .then(|| quote!(#[allow(improper_ctypes_definitions)]));
    Ok(quote! {
        #[cfg(debug_assertions)]
        #[inline(never)]
        #improper_ctypes
        #stacked
        #[cfg(not(debug_assertions))]
        #plain
    })
}
