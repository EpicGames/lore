// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use proc_macro2::Span;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use quote::format_ident;
use quote::quote;
use quote::quote_spanned;
use syn::Attribute;
use syn::FnArg;
use syn::ImplItem;
use syn::ImplItemFn;
use syn::ItemImpl;
use syn::Lifetime;
use syn::Pat;
use syn::PatType;
use syn::Receiver;
use syn::ReturnType;
use syn::Signature;
use syn::Type;
use syn::TypeReference;
use syn::ext::IdentExt;
use syn::parse_quote;
use syn::visit_mut::VisitMut;

/// Expands `#[async_trait_impl]` with the attribute's arguments `args` on the impl `item`, as
/// `lore_macro::async_trait_impl` documents, or the error that rejects them.
pub fn async_trait_impl(args: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    if !args.is_empty() {
        return Err(syn::Error::new_spanned(
            args,
            "`async_trait_impl` takes no arguments",
        ));
    }
    let mut input: ItemImpl = syn::parse2(item)?;
    let Some((_, trait_path, _)) = input.trait_.clone() else {
        return Err(syn::Error::new_spanned(
            &input.self_ty,
            "`async_trait_impl` implements a trait",
        ));
    };
    if let Some(param) = input.generics.params.first() {
        return Err(syn::Error::new_spanned(
            param,
            "`async_trait_impl` takes an impl with no generic parameters, whose bounds the \
             inherent functions would need",
        ));
    }
    if holds_an_elided_lifetime(&input.self_ty, &trait_path) {
        return Err(syn::Error::new_spanned(
            &input.self_ty,
            "`async_trait_impl` takes an impl whose header elides no lifetime, which would be a \
             generic parameter of the impl",
        ));
    }
    if let Some(where_clause) = &input.generics.where_clause {
        return Err(syn::Error::new_spanned(
            where_clause,
            "`async_trait_impl` takes an impl with no where-clauses, under which each future would \
             be proved `Send` again",
        ));
    }
    let mut inherent = Vec::new();
    for item in &mut input.items {
        let ImplItem::Fn(method) = item else {
            continue;
        };
        if method.sig.asyncness.is_none() {
            continue;
        }
        inherent.push(expand_method(method, &trait_path)?);
    }

    let self_ty = &input.self_ty;
    let impl_attrs = input.attrs.iter().filter(|attr| is_cfg_or_lint_level(attr));
    Ok(quote! {
        #(#impl_attrs)*
        impl #self_ty {
            #(#inherent)*
        }

        #input
    })
}

/// Rewrites `async fn name(..) -> R { .. }` into an inherent `fn` that boxes the body's future
/// under one lifetime and no where-clauses, in the form `#[async_trait]` gives the body, and the
/// trait method in the form `#[async_trait]` gives it, which returns that box. Returns the inherent
/// `fn`, and leaves the trait method in `method`.
fn expand_method(method: &mut ImplItemFn, trait_path: &syn::Path) -> syn::Result<TokenStream> {
    let sig = &method.sig;
    if let Some(param) = sig.generics.params.first() {
        return Err(syn::Error::new_spanned(
            param,
            "`async_trait_impl` takes no generic parameters on a method",
        ));
    }
    if let Some(unsafety) = &sig.unsafety {
        return Err(syn::Error::new_spanned(
            unsafety,
            "`async_trait_impl` takes no `unsafe` method",
        ));
    }
    if let ReturnType::Type(_, ret) = &sig.output
        && contains_impl_trait(ret)
    {
        return Err(syn::Error::new_spanned(
            ret,
            "`async_trait_impl` takes no `impl Trait` return type, which the inherent function \
             can't name",
        ));
    }
    if let ReturnType::Type(_, ret) = &sig.output
        && elides_a_lifetime(ret)
        && sig
            .inputs
            .iter()
            .any(|input| matches!(input, FnArg::Typed(arg) if elides_a_lifetime(&arg.ty)))
    {
        return Err(syn::Error::new_spanned(
            ret,
            "`async_trait_impl` takes no return type that elides a lifetime beside an argument \
             that elides one, as the inherent function gives them all one lifetime",
        ));
    }
    let attrs = MethodAttrs::split(method.attrs.drain(..))?;
    let mut qualify = QualifySelf(trait_path);
    let inputs = Inputs::of(sig, &mut qualify)?;

    let mut inherent_output = sig.output.clone();
    qualify.visit_return_type_mut(&mut inherent_output);
    let mut block = method.block.clone();
    qualify.visit_block_mut(&mut block);
    let body = boxed_body(&inherent_output, &inputs.decls, &block);

    let boxed_name = boxed_name(trait_path, &sig.ident);
    let async_span = sig
        .asyncness
        .map_or_else(Span::call_site, |token| token.span);
    let boxed = boxed_fn(
        &attrs,
        &boxed_name,
        &inputs,
        &output_type(&inherent_output),
        quote_spanned!(async_span=> Box::pin(async move { #body })),
    );
    *method = trait_method(
        &attrs,
        &sig.ident,
        &boxed_name,
        &inputs,
        &output_type(&sig.output),
    );
    Ok(boxed)
}

/// The name of the inherent `fn` that boxes the body of method `name` of the trait at `trait_path`,
/// unique per trait path, generic arguments aside.
fn boxed_name(trait_path: &syn::Path, name: &syn::Ident) -> syn::Ident {
    let prefix: Vec<String> = trait_path
        .segments
        .iter()
        .map(|segment| segment.ident.unraw().to_string().to_lowercase())
        .collect();
    format_ident!("__{}_{}_boxed", prefix.join("_"), name)
}

/// The type a function with return type `output` returns.
fn output_type(output: &ReturnType) -> TokenStream {
    match output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, ty) => quote!(#ty),
    }
}

/// A method's attributes, by the function they go on, as [`AttrPlace`] places them.
struct MethodAttrs {
    on_trait: Vec<Attribute>,
    on_boxed: Vec<Attribute>,
    on_both: Vec<Attribute>,
}

impl MethodAttrs {
    /// Places each of `attrs`. Refuses an `instrument` that doesn't name its span, which would be
    /// named after the inherent `fn`, and a `cfg_attr` that applies other than lint levels.
    fn split(attrs: impl Iterator<Item = Attribute>) -> syn::Result<Self> {
        let mut split = MethodAttrs {
            on_trait: Vec::new(),
            on_boxed: Vec::new(),
            on_both: Vec::new(),
        };
        for attr in attrs {
            if attr.path().is_ident("cfg_attr") && !is_cfg_attr_of_lint_levels(&attr) {
                return Err(syn::Error::new_spanned(
                    attr,
                    "`async_trait_impl` takes `cfg_attr` on a method only over lint levels, as the \
                     function each attribute goes on depends on the attribute",
                ));
            }
            if is_instrument(&attr) && !names_its_span(&attr) {
                return Err(syn::Error::new_spanned(
                    attr,
                    "`async_trait_impl` takes `instrument` with a `name`, as the function it \
                     instruments has a name of its own",
                ));
            }
            match AttrPlace::of(&attr) {
                AttrPlace::Trait => split.on_trait.push(attr),
                AttrPlace::Boxed => split.on_boxed.push(attr),
                AttrPlace::Both => split.on_both.push(attr),
            }
        }
        Ok(split)
    }
}

/// A method's inputs as each of its two functions declares and passes them.
struct Inputs {
    /// The inherent `fn`'s inputs: the method's own patterns, every elided lifetime as `shared`.
    boxed: Vec<TokenStream>,
    /// The trait method's inputs: a positional name for each argument, and the lifetimes
    /// `#[async_trait]` names.
    trait_method: Vec<TokenStream>,
    /// What the trait method passes to the inherent `fn`.
    forwarded: Vec<TokenStream>,
    /// The statements that move each argument not passed by reference into the future, as
    /// `#[async_trait]` does.
    decls: Vec<TokenStream>,
    /// The inherent `fn`'s one lifetime.
    shared: Lifetime,
    /// The trait method's lifetimes, one per elided lifetime.
    elided: Vec<Lifetime>,
    has_self: bool,
}

impl Inputs {
    /// The inputs of `sig`, with `Self::X` written through `qualify` in the inherent `fn`'s.
    fn of(sig: &Signature, qualify: &mut QualifySelf<'_>) -> syn::Result<Self> {
        let named: Vec<String> = sig
            .inputs
            .iter()
            .filter_map(|input| match input {
                FnArg::Typed(arg) => match &*arg.pat {
                    Pat::Ident(pat) => Some(pat.ident.to_string()),
                    _ => None,
                },
                FnArg::Receiver(_) => None,
            })
            .collect();
        let mut inputs = Inputs {
            boxed: Vec::new(),
            trait_method: Vec::new(),
            forwarded: Vec::new(),
            decls: Vec::new(),
            shared: Lifetime::new("'__boxed", Span::call_site()),
            elided: Vec::new(),
            has_self: false,
        };
        for (index, input) in sig.inputs.iter().enumerate() {
            match input {
                FnArg::Receiver(receiver) => inputs.push_receiver(receiver),
                FnArg::Typed(arg) => inputs.push_typed(index, arg, &named, qualify)?,
            }
        }
        Ok(inputs)
    }

    /// Adds `self` in whatever form. A `self` taken by value, which the body may not use, is moved
    /// into the future all the same, so it lives as long as the future.
    fn push_receiver(&mut self, receiver: &Receiver) {
        self.has_self = true;
        let mut boxed = receiver.clone();
        let mut trait_receiver = receiver.clone();
        if receiver.reference.is_none() {
            trait_receiver.mutability = None;
            self.decls.push(quote!(let _ = &self;));
        }
        let shared = &self.shared;
        name_lifetimes_receiver(&mut boxed, &mut NameElided(|| shared.clone()));
        let elided = &mut self.elided;
        name_lifetimes_receiver(
            &mut trait_receiver,
            &mut NameElided(|| next_numbered(elided)),
        );
        self.boxed.push(quote!(#boxed));
        self.trait_method.push(quote!(#trait_receiver));
        self.forwarded.push(quote!(self));
    }

    /// Adds argument `index`, `arg`, under a positional name that none of the method's argument
    /// names `named` takes. Refuses an attribute on the argument, an `impl Trait` type and a
    /// pattern other than an identifier or `_`.
    fn push_typed(
        &mut self,
        index: usize,
        arg: &PatType,
        named: &[String],
        qualify: &mut QualifySelf<'_>,
    ) -> syn::Result<()> {
        if let Some(attr) = arg.attrs.first() {
            return Err(syn::Error::new_spanned(
                attr,
                "`async_trait_impl` takes no attribute on an argument",
            ));
        }
        if contains_impl_trait(&arg.ty) {
            return Err(syn::Error::new_spanned(
                &arg.ty,
                "`async_trait_impl` takes no `impl Trait` argument, which makes a method generic",
            ));
        }
        let mut positional = format_ident!("__arg{}", index);
        while named.iter().any(|name| positional == name) {
            positional = format_ident!("{}_", positional);
        }
        let mut boxed = (*arg.ty).clone();
        qualify.visit_type_mut(&mut boxed);
        let shared = &self.shared;
        NameElided(|| shared.clone()).visit_type_mut(&mut boxed);
        let mut trait_ty = (*arg.ty).clone();
        let elided = &mut self.elided;
        NameElided(|| next_numbered(elided)).visit_type_mut(&mut trait_ty);
        let by_reference = matches!(*arg.ty, Type::Reference(_));
        let pat = match &*arg.pat {
            Pat::Ident(pat) if pat.subpat.is_none() && pat.by_ref.is_none() => {
                if by_reference {
                    quote!(#pat)
                } else {
                    let ident = &pat.ident;
                    let mutability = &pat.mutability;
                    self.decls.push(quote!(let #mutability #ident = #ident;));
                    quote!(#ident)
                }
            }
            Pat::Wild(_) => {
                if !by_reference {
                    self.decls.push(quote!(let #positional = #positional;));
                }
                quote!(#positional)
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "`async_trait_impl` takes an identifier or `_` as an argument's pattern",
                ));
            }
        };
        self.boxed.push(quote!(#pat: #boxed));
        self.trait_method.push(quote!(#positional: #trait_ty));
        self.forwarded.push(quote!(#positional));
        Ok(())
    }
}

/// The body of the boxed `async move` block, as `#[async_trait]` writes it: `decls`, then `block`
/// bound to a local of the return type `output`. The unreachable early return gives the block's
/// `return` statements their type.
fn boxed_body(output: &ReturnType, decls: &[TokenStream], block: &syn::Block) -> TokenStream {
    match output {
        ReturnType::Default => quote! {
            #(#decls)*
            let _: () = #block;
        },
        ReturnType::Type(_, ret) => quote! {
            if let ::core::option::Option::Some(__ret) = ::core::option::Option::None::<#ret> {
                #[allow(unreachable_code)]
                return __ret;
            }
            #(#decls)*
            let __ret: #ret = #block;
            #[allow(unreachable_code)]
            __ret
        },
    }
}

/// The inherent `fn` `name`, which returns `box_pin`, a box of a future of `output`.
fn boxed_fn(
    attrs: &MethodAttrs,
    name: &syn::Ident,
    inputs: &Inputs,
    output: &TokenStream,
    box_pin: TokenStream,
) -> TokenStream {
    let MethodAttrs {
        on_boxed, on_both, ..
    } = attrs;
    let Inputs { boxed, shared, .. } = inputs;
    quote! {
        #(#on_both)*
        #(#on_boxed)*
        #[doc(hidden)]
        #[allow(
            clippy::type_complexity,
            clippy::too_many_arguments,
            clippy::let_unit_value,
            clippy::no_effect_underscore_binding,
            clippy::shadow_same,
            clippy::used_underscore_binding,
            clippy::diverging_sub_expression
        )]
        fn #name<#shared>(#(#boxed),*)
            -> ::core::pin::Pin<
                Box<dyn ::core::future::Future<Output = #output> + ::core::marker::Send + #shared>,
            >
        {
            #box_pin
        }
    }
}

/// The trait method `name` in the form `#[async_trait]` gives it, returning the box of the
/// inherent `fn` `boxed_name`, a future of `output`.
fn trait_method(
    attrs: &MethodAttrs,
    name: &syn::Ident,
    boxed_name: &syn::Ident,
    inputs: &Inputs,
    output: &TokenStream,
) -> ImplItemFn {
    let MethodAttrs {
        on_trait, on_both, ..
    } = attrs;
    let Inputs {
        trait_method,
        forwarded,
        elided,
        has_self,
        ..
    } = inputs;
    let self_bound = has_self.then(|| quote!(Self: 'async_trait,));
    parse_quote! {
        #(#on_both)*
        #(#on_trait)*
        #[allow(clippy::type_complexity, clippy::needless_lifetimes)]
        fn #name<#(#elided,)* 'async_trait>(#(#trait_method),*)
            -> ::core::pin::Pin<
                Box<
                    dyn ::core::future::Future<Output = #output>
                        + ::core::marker::Send
                        + 'async_trait,
                >,
            >
        where
            #(#elided: 'async_trait,)*
            #self_bound
        {
            Self::#boxed_name(#(#forwarded),*)
        }
    }
}

/// Which of the functions a method becomes takes one of its attributes.
enum AttrPlace {
    /// The trait method, as `#[async_trait]` leaves the attribute on the method it rewrites: its
    /// documentation, and an attribute macro that sees the rewritten method, a plain `fn`.
    Trait,
    /// The function that boxes the body: `instrument`, which wraps the future of a
    /// `Box::pin(async move { .. })` as it wraps the one `#[async_trait]` writes, and `expect`,
    /// whose lint can only fire in the body.
    Boxed,
    /// Both: `cfg`, the other lint levels, and a `cfg_attr` of lint levels.
    Both,
}

impl AttrPlace {
    fn of(attr: &Attribute) -> Self {
        let path = attr.path();
        if is_cfg_or_lint_level(attr) {
            return AttrPlace::Both;
        }
        if path.is_ident("expect") {
            return AttrPlace::Boxed;
        }
        if is_instrument(attr) {
            return AttrPlace::Boxed;
        }
        AttrPlace::Trait
    }
}

/// Whether `ty` holds an `impl Trait`.
fn contains_impl_trait(ty: &Type) -> bool {
    struct Find(bool);
    impl syn::visit::Visit<'_> for Find {
        fn visit_type_impl_trait(&mut self, _: &syn::TypeImplTrait) {
            self.0 = true;
        }
    }
    let mut find = Find(false);
    syn::visit::Visit::visit_type(&mut find, ty);
    find.0
}

/// Whether an impl header of type `self_ty` and trait `trait_path` holds an elided lifetime.
fn holds_an_elided_lifetime(self_ty: &Type, trait_path: &syn::Path) -> bool {
    let mut find = FindElided(false);
    syn::visit::Visit::visit_type(&mut find, self_ty);
    syn::visit::Visit::visit_path(&mut find, trait_path);
    find.0
}

/// Whether `ty` holds an elided lifetime.
fn elides_a_lifetime(ty: &Type) -> bool {
    let mut find = FindElided(false);
    syn::visit::Visit::visit_type(&mut find, ty);
    find.0
}

/// Finds an elided lifetime: `'_` or a reference without a lifetime.
struct FindElided(bool);

impl syn::visit::Visit<'_> for FindElided {
    fn visit_lifetime(&mut self, lifetime: &Lifetime) {
        self.0 |= lifetime.ident == "_";
    }

    fn visit_type_reference(&mut self, ty: &TypeReference) {
        self.0 |= ty.lifetime.is_none();
        syn::visit::visit_type_reference(self, ty);
    }
}

/// Whether `attr` is `instrument`, by whatever path.
fn is_instrument(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "instrument")
}

/// Whether an `instrument` attribute names its span with an argument `name = ..` of its own, not a
/// `name` within another argument, such as `parent = name` or `skip(name)`.
fn names_its_span(attr: &Attribute) -> bool {
    let syn::Meta::List(list) = &attr.meta else {
        return false;
    };
    let mut at_argument_start = true;
    let mut tokens = list.tokens.clone().into_iter().peekable();
    while let Some(token) = tokens.next() {
        if at_argument_start
            && matches!(&token, TokenTree::Ident(ident) if ident == "name")
            && matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '=')
        {
            return true;
        }
        at_argument_start = matches!(&token, TokenTree::Punct(punct) if punct.as_char() == ',');
    }
    false
}

/// Whether `attr` is `cfg`, a lint level (`allow`, `warn`, `deny` or `forbid`), or a `cfg_attr`
/// that applies only lint levels.
fn is_cfg_or_lint_level(attr: &Attribute) -> bool {
    attr.path().is_ident("cfg") || is_lint_level(attr.path()) || is_cfg_attr_of_lint_levels(attr)
}

/// Whether `path` names a lint level.
fn is_lint_level(path: &syn::Path) -> bool {
    ["allow", "warn", "deny", "forbid"]
        .iter()
        .any(|name| path.is_ident(name))
}

/// Whether `attr` is a `cfg_attr` whose attributes, after its condition, are all lint levels.
fn is_cfg_attr_of_lint_levels(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg_attr") {
        return false;
    }
    let Ok(metas) = attr.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    metas.len() > 1 && metas.iter().skip(1).all(|meta| is_lint_level(meta.path()))
}

/// Writes `Self::Name` in a type as `<Self as Trait>::Name`, which an inherent impl needs for an
/// associated type of the trait.
struct QualifySelf<'a>(&'a syn::Path);

impl VisitMut for QualifySelf<'_> {
    fn visit_type_path_mut(&mut self, ty: &mut syn::TypePath) {
        if ty.qself.is_none() && ty.path.segments.len() > 1 && ty.path.segments[0].ident == "Self" {
            let trait_path = self.0;
            let rest: Vec<_> = ty.path.segments.iter().skip(1).cloned().collect();
            *ty = parse_quote!(<Self as #trait_path>::#(#rest)::*);
        }
        syn::visit_mut::visit_type_path_mut(self, ty);
    }

    /// Leaves an item declared in the body as it is: its `Self` is its own.
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

/// Names each elided lifetime of a signature with the lifetime its function gives.
struct NameElided<F>(F);

impl<F: FnMut() -> Lifetime> VisitMut for NameElided<F> {
    fn visit_type_reference_mut(&mut self, ty: &mut TypeReference) {
        if ty.lifetime.is_none() {
            ty.lifetime = Some((self.0)());
        }
        syn::visit_mut::visit_type_reference_mut(self, ty);
    }

    fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
        if lifetime.ident == "_" {
            *lifetime = (self.0)();
        }
    }
}

/// The next lifetime `#[async_trait]` names for an elided lifetime, `'life0` on, added to `elided`.
fn next_numbered(elided: &mut Vec<Lifetime>) -> Lifetime {
    let lifetime = Lifetime::new(&format!("'life{}", elided.len()), Span::call_site());
    elided.push(lifetime.clone());
    lifetime
}

fn name_lifetimes_receiver<F: FnMut() -> Lifetime>(
    receiver: &mut Receiver,
    elided: &mut NameElided<F>,
) {
    if let Some((_, lifetime)) = &mut receiver.reference {
        match lifetime {
            None => *lifetime = Some((elided.0)()),
            Some(lifetime) => elided.visit_lifetime_mut(lifetime),
        }
    }
    if receiver.colon_token.is_some() {
        elided.visit_type_mut(&mut receiver.ty);
    }
}
