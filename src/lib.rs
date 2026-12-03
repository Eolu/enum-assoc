#![doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"))]

use proc_macro::TokenStream;
use quote::{ToTokens, quote};
use syn::{
    Error, FieldValue, FieldsNamed, FieldsUnnamed, FnArg, Result, Token, Type, Variant, braced,
    parenthesized, parse::Parser, parse_quote_spanned, punctuated::Punctuated, spanned::Spanned,
};

const FUNC_ATTR: &str = "func";
const ASSOC_ATTR: &str = "assoc";

#[manyhow::manyhow]
#[proc_macro_derive(Assoc, attributes(func, assoc))]
pub fn derive_assoc(input: TokenStream) -> Result<TokenStream> {
    impl_macro(&syn::parse(input)?)
        //.map(|t| {println!("{}", quote!(#t)); t})
        .map(From::from)
}

fn impl_macro(ast: &syn::DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &ast.ident;
    let generics = &ast.generics;
    let generic_params = &generics.params;
    let where_clause = &generics.where_clause;
    let fns = ast
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident(FUNC_ATTR))
        .map(|attr| syn::parse2::<DeriveFuncs>(attr.meta.to_token_stream()))
        .collect::<Result<Vec<DeriveFuncs>>>()?;
    let enum_default_fields = assoc_default_flag(&ast.attrs, false)?;
    let variants: Vec<&Variant> = if let syn::Data::Enum(data) = &ast.data {
        for variant in &data.variants {
            assoc_default_flag(&variant.attrs, true)?;
            for field in variant.fields.iter() {
                assoc_default_flag(&field.attrs, false)?;
            }
        }
        data.variants.iter().collect()
    } else {
        panic!("#[derive(Assoc)] only applicable to enums")
    };
    let mut impls: Vec<proc_macro2::TokenStream> = Vec::new();
    for DeriveFuncs(items) in fns {
        let mut associated_funcs = Vec::new();
        for item in &items {
            match item {
                DeriveItem::Func(func) => associated_funcs.push(func.assoc_name.clone()),
                DeriveItem::Impl(imp) => {
                    associated_funcs.extend(imp.funcs.iter().map(|f| f.assoc_name.clone()))
                }
            }
        }
        let mut functions = Vec::new();
        for item in items {
            match item {
                DeriveItem::Func(func) => functions.push(build_function(
                    &variants,
                    &func,
                    &associated_funcs,
                    name,
                    false,
                    enum_default_fields,
                )?),
                DeriveItem::Impl(imp) => {
                    // A trait implementation for a type other than the enum cannot
                    // return enum variants, so all of its methods are forward
                    // associations even when they have no `self` parameter.
                    let trait_impl_for_other =
                        imp.trait_.is_some() && !type_is_enum(&imp.self_ty, name);
                    let mut methods = Vec::new();
                    for func in &imp.funcs {
                        if imp.trait_.is_some() && !matches!(func.vis, syn::Visibility::Inherited) {
                            return Err(Error::new_spanned(
                                &func.vis,
                                "Trait implementation methods cannot have a visibility modifier",
                            ));
                        }
                        methods.push(build_function(
                            &variants,
                            func,
                            &associated_funcs,
                            name,
                            trait_impl_for_other,
                            enum_default_fields,
                        )?);
                    }
                    impls.push(build_impl(&imp, &methods));
                }
            }
        }
        if !functions.is_empty() {
            impls.push(quote! {
                #[allow(clippy::used_underscore_binding)]
                impl <#generic_params> #name #generics #where_clause
                {
                    #(#functions)*
                }
            });
        }
    }
    Ok(quote! { #(#impls)* })
}

fn build_impl(imp: &DeriveImpl, methods: &[proc_macro2::TokenStream]) -> proc_macro2::TokenStream {
    let unsafety = &imp.unsafety;
    let generics = &imp.generics;
    let where_clause = &generics.where_clause;
    let self_ty = &imp.self_ty;
    let header = if let Some((bang, trait_path, for_token)) = &imp.trait_ {
        quote!(impl #generics #bang #trait_path #for_token #self_ty #where_clause)
    } else {
        quote!(impl #generics #self_ty #where_clause)
    };
    quote! {
        #[allow(clippy::used_underscore_binding)]
        #unsafety #header
        {
            #(#methods)*
        }
    }
}

fn type_is_enum(ty: &Type, name: &syn::Ident) -> bool {
    match ty {
        Type::Path(type_path) if type_path.qself.is_none() => type_path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == *name),
        Type::Group(group) => type_is_enum(&group.elem, name),
        Type::Paren(paren) => type_is_enum(&paren.elem, name),
        _ => false,
    }
}

fn build_function(
    variants: &[&Variant],
    func: &DeriveFunc,
    associated_funcs: &[syn::Ident],
    enum_name: &syn::Ident,
    trait_impl_for_other: bool,
    enum_default_fields: Option<bool>,
) -> Result<proc_macro2::TokenStream> {
    let vis = &func.vis;
    let sig = &func.sig;
    // has_self determines whether or not this a reverse assoc, except for trait
    // implementations on other types, which can only use forward associations.
    let has_self = match func.sig.inputs.first() {
        Some(FnArg::Receiver(_)) => true,
        Some(FnArg::Typed(pat_type)) => {
            let pat = &pat_type.pat;
            quote!(#pat).to_string().trim() == "self"
        }
        None => false,
    };
    let is_reverse = !has_self && !trait_impl_for_other;
    // `Self` is the enum in inherent impls and in trait impls for the enum
    // itself, but it is a different type in trait impls on other types.
    let enum_path = if trait_impl_for_other {
        quote!(#enum_name)
    } else {
        quote!(Self)
    };
    let is_option = if let syn::ReturnType::Type(_, ty) = &func.sig.output {
        let s = quote!(#ty).to_string();
        let trimmed = s.trim();
        trimmed.starts_with("Option") && trimmed.len() > 6 && trimmed[6..].trim().starts_with('<')
    } else {
        false
    };
    let mut arms = variants
        .iter()
        .map(|variant| {
            build_variant_arm(
                variant,
                &func.assoc_name,
                associated_funcs.iter().cloned(),
                is_option,
                is_reverse,
                func.def.as_ref(),
                &enum_path,
                enum_default_fields,
            )
        })
        .collect::<Result<Vec<(proc_macro2::TokenStream, Wildcard)>>>()?;
    if is_option
        && !arms
            .iter()
            .any(|(_, wildcard)| matches!(wildcard, Wildcard::True))
    {
        arms.push((quote!(_ => None,), Wildcard::True))
    }
    // make sure wildcards are last
    if is_reverse {
        arms.sort_by(|(_, wildcard1), (_, wildcard2)| wildcard1.cmp(wildcard2));
    }
    let arms = arms.into_iter().map(|(toks, _)| toks);
    let match_on = if is_reverse {
        let mut result = quote!();
        for input in &func.sig.inputs {
            match input {
                FnArg::Receiver(_) => {
                    result = quote!(self);
                    break;
                }
                FnArg::Typed(pat_type) => {
                    let pat = &pat_type.pat;
                    result = if result.is_empty() {
                        quote!(#pat)
                    } else {
                        quote!(#result, #pat)
                    };
                }
            }
        }
        if func.sig.inputs.is_empty() {
            return Err(syn::Error::new(func.span, "Missing parameter"));
        }
        if func.sig.inputs.len() > 1 {
            result = quote!((#result));
        }
        result
    } else if has_self {
        quote!(self)
    } else {
        match func.sig.inputs.first() {
            Some(FnArg::Typed(pat_type)) => {
                let pat = &pat_type.pat;
                quote!(#pat)
            }
            _ => return Err(syn::Error::new(func.span, "Missing parameter")),
        }
    };
    Ok(quote! {
        #vis #sig
        {
            match #match_on
            {
                #(#arms)*
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn build_variant_arm(
    variant: &Variant,
    func: &syn::Ident,
    mut assoc_funcs: impl Iterator<Item = syn::Ident>,
    is_option: bool,
    is_reverse: bool,
    def: Option<&proc_macro2::TokenStream>,
    enum_path: &proc_macro2::TokenStream,
    enum_default_fields: Option<bool>,
) -> Result<(proc_macro2::TokenStream, Wildcard)> {
    // Partially parse associations
    let assocs = Association::get_variant_assocs(variant, is_reverse).filter(|assoc| {
        assoc.func == *func || assoc_funcs.any(|assoc_func| assoc_func == assoc.func)
    });
    if is_reverse {
        build_rev_assoc(assocs, variant, is_option, enum_path, enum_default_fields)
    } else {
        build_fwd_assoc(assocs, variant, is_option, func, def, enum_path)
    }
}

fn build_fwd_assoc(
    assocs: impl Iterator<Item = Association>,
    variant: &Variant,
    is_option: bool,
    func_ident: &syn::Ident,
    def: Option<&proc_macro2::TokenStream>,
    enum_path: &proc_macro2::TokenStream,
) -> Result<(proc_macro2::TokenStream, Wildcard)> {
    let var_ident = &variant.ident;
    let fields = match &variant.fields {
        syn::Fields::Named(fields) => {
            let named = fields
                .named
                .iter()
                .map(|f| {
                    let ident = &f.ident;
                    let val: &Option<proc_macro2::Ident> = &f.ident.as_ref().map(|s| {
                        proc_macro2::Ident::new(&("_".to_string() + &s.to_string()), f.span())
                    });
                    quote!(#ident: #val)
                })
                .collect::<Vec<proc_macro2::TokenStream>>();
            quote!({#(#named),*})
        }
        syn::Fields::Unnamed(fields) => {
            let unnamed = fields
                .unnamed
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let ident =
                        proc_macro2::Ident::new(&("_".to_string() + &i.to_string()), f.span());
                    quote!(#ident)
                })
                .collect::<Vec<proc_macro2::TokenStream>>();
            quote!((#(#unnamed),*))
        }
        syn::Fields::Unit => quote!(),
    };
    let assocs = assocs
        .filter_map(|assoc| {
            if let AssociationType::Forward(expr) = assoc.assoc {
                Some(Ok(expr))
            } else {
                None
            }
        })
        .collect::<Result<Vec<syn::Expr>>>()?;
    match assocs.len() {
        0 => {
            if let Some(tokens) = def {
                Ok(quote! { #enum_path::#var_ident #fields => #tokens, })
            } else if is_option {
                Ok(quote! { #enum_path::#var_ident #fields => None, })
            } else {
                Err(Error::new_spanned(
                    variant,
                    format!("Missing `assoc` attribute for {func_ident}"),
                ))
            }
        }
        1 => {
            let val = &assocs[0];
            if is_option {
                if quote!(#val).to_string().trim() == "None" {
                    Ok(quote! { #enum_path::#var_ident #fields => #val, })
                } else {
                    Ok(quote! { #enum_path::#var_ident #fields => Some(#val), })
                }
            } else {
                Ok(quote! { #enum_path::#var_ident #fields => #val, })
            }
        }
        _ => Err(Error::new_spanned(
            variant,
            format!("Too many `assoc` attributes for {func_ident}"),
        )),
    }
    .map(|toks| (toks, Wildcard::None))
}

fn build_rev_assoc(
    assocs: impl Iterator<Item = Association>,
    variant: &Variant,
    is_option: bool,
    enum_path: &proc_macro2::TokenStream,
    enum_default_fields: Option<bool>,
) -> Result<(proc_macro2::TokenStream, Wildcard)> {
    let assocs = assocs
        .filter_map(|assoc| {
            if let AssociationType::Reverse(pat) = assoc.assoc {
                Some(Ok(pat))
            } else {
                None
            }
        })
        .collect::<Result<Vec<syn::Pat>>>()?;
    if assocs.is_empty() {
        return Ok((quote!(), Wildcard::False));
    }
    let variant_default_fields = assoc_default_flag(&variant.attrs, true)?;
    let constructed = reverse_variant_expr(
        variant,
        enum_path,
        variant_default_fields,
        enum_default_fields,
    )?;
    let mut concrete_pats: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut wildcard_pat: Option<proc_macro2::TokenStream> = None;
    let mut wildcard_status = Wildcard::False;
    for pat in &assocs {
        let arm_rhs = if is_option {
            quote!(Some(#constructed))
        } else {
            constructed.clone()
        };
        let arm = quote!(#pat => #arm_rhs,);
        if matches!(pat, syn::Pat::Wild(_)) {
            if wildcard_pat.is_some() {
                return Err(syn::Error::new_spanned(
                    pat,
                    "Only 1 wildcard allowed per reverse association",
                ));
            }
            wildcard_status = Wildcard::True;
            wildcard_pat = Some(arm);
        } else {
            concrete_pats.push(arm);
        }
    }
    if let Some(wildcard_pat) = wildcard_pat {
        concrete_pats.push(wildcard_pat)
    }
    Ok((quote!(#(#concrete_pats) *), wildcard_status))
}

/// `None` inherits from the wider scope. `Some(true)` fills fields with
/// `Default::default()`. `Some(false)` constructs each field by naming its type.
///
/// The flag is the bare word `default` or `!default` inside `#[assoc(...)]`, and
/// may share that list with `name = value` associations when `allow_associations`
/// is set.
fn assoc_default_flag(attrs: &[syn::Attribute], allow_associations: bool) -> Result<Option<bool>> {
    let mut found = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident(ASSOC_ATTR)) {
        let syn::Meta::List(meta_list) = &attr.meta else {
            if allow_associations {
                continue;
            }
            return Err(Error::new_spanned(
                attr,
                "`assoc` here only accepts `default` or `!default`",
            ));
        };
        let (flag, rest) = split_default_flags(meta_list.tokens.clone())?;
        if !rest.is_empty() && !allow_associations {
            return Err(Error::new_spanned(
                attr,
                "`assoc` here only accepts `default` or `!default`",
            ));
        }
        if let Some(value) = flag {
            if found.is_some() {
                return Err(Error::new_spanned(
                    attr,
                    "duplicate `default` option in `assoc`",
                ));
            }
            found = Some(value);
        } else if rest.is_empty() && !allow_associations {
            return Err(Error::new_spanned(attr, "expected `default` or `!default`"));
        }
    }
    Ok(found)
}

/// Split bare `default` / `!default` items out of an `assoc` list. Other items
/// are returned unchanged so they can be parsed as associations.
fn split_default_flags(
    tokens: proc_macro2::TokenStream,
) -> Result<(Option<bool>, proc_macro2::TokenStream)> {
    fn parse(input: syn::parse::ParseStream) -> Result<(Option<bool>, proc_macro2::TokenStream)> {
        let mut default_fields = None;
        let mut rest = proc_macro2::TokenStream::new();
        let mut rest_items = 0usize;
        while !input.is_empty() {
            if peek_default_flag(input) {
                let (value, span) = parse_default_flag(input)?;
                if let Some(prev) = default_fields {
                    let msg = if prev == value {
                        "duplicate `default`"
                    } else {
                        "conflicting `default` and `!default`"
                    };
                    return Err(Error::new(span, msg));
                }
                default_fields = Some(value);
            } else {
                let item = take_until_comma(input)?;
                if rest_items > 0 {
                    rest.extend(quote!(,));
                }
                rest.extend(item);
                rest_items += 1;
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok((default_fields, rest))
    }
    Parser::parse2(parse, tokens)
}

fn peek_default_flag(input: syn::parse::ParseStream) -> bool {
    let fork = input.fork();
    if fork.peek(Token![!]) {
        if fork.parse::<Token![!]>().is_err() {
            return false;
        }
        let Ok(ident) = fork.parse::<syn::Ident>() else {
            return false;
        };
        return ident == "default";
    }
    let Ok(ident) = fork.parse::<syn::Ident>() else {
        return false;
    };
    ident == "default" && (fork.is_empty() || fork.peek(Token![,]))
}

fn parse_default_flag(input: syn::parse::ParseStream) -> Result<(bool, proc_macro2::Span)> {
    if input.peek(Token![!]) {
        let bang: Token![!] = input.parse()?;
        let ident: syn::Ident = input.parse()?;
        if ident != "default" {
            return Err(Error::new(ident.span(), "expected `default` after `!`"));
        }
        if !(input.is_empty() || input.peek(Token![,])) {
            return Err(Error::new(
                ident.span(),
                "`!default` is a bare option and cannot be assigned",
            ));
        }
        Ok((false, bang.span))
    } else {
        let ident: syn::Ident = input.parse()?;
        Ok((true, ident.span()))
    }
}

fn take_until_comma(input: syn::parse::ParseStream) -> Result<proc_macro2::TokenStream> {
    let mut item = proc_macro2::TokenStream::new();
    while !input.is_empty() && !input.peek(Token![,]) {
        let tt = input.step(|cursor| {
            cursor
                .token_tree()
                .ok_or_else(|| cursor.error("expected token"))
        })?;
        item.extend(std::iter::once(tt));
    }
    if item.is_empty() {
        return Err(input.error("expected an `assoc` item"));
    }
    Ok(item)
}

fn reverse_variant_expr(
    variant: &Variant,
    enum_path: &proc_macro2::TokenStream,
    variant_default_fields: Option<bool>,
    enum_default_fields: Option<bool>,
) -> Result<proc_macro2::TokenStream> {
    let var_ident = &variant.ident;
    match &variant.fields {
        syn::Fields::Named(FieldsNamed { brace_token, named }) => {
            let items = named
                .iter()
                .map(|field| {
                    let name = field.ident.as_ref().ok_or_else(|| {
                        Error::new_spanned(field, "struct variant field is missing a name")
                    })?;
                    let expr =
                        field_value_expr(field, variant_default_fields, enum_default_fields)?;
                    Ok::<FieldValue, Error>(parse_quote_spanned! { field.span() => #name: #expr })
                })
                .collect::<Result<Punctuated<FieldValue, Token![,]>>>()?;
            let mut arm_rhs = quote!(#enum_path::#var_ident);
            brace_token.surround(&mut arm_rhs, |tokens| items.to_tokens(tokens));
            Ok(arm_rhs)
        }
        syn::Fields::Unnamed(FieldsUnnamed {
            paren_token,
            unnamed,
        }) => {
            let items = unnamed
                .iter()
                .map(|field| field_value_expr(field, variant_default_fields, enum_default_fields))
                .collect::<Result<Punctuated<syn::Expr, Token![,]>>>()?;
            let mut arm_rhs = quote!(#enum_path::#var_ident);
            paren_token.surround(&mut arm_rhs, |tokens| items.to_tokens(tokens));
            Ok(arm_rhs)
        }
        syn::Fields::Unit => Ok(quote!(#enum_path::#var_ident)),
    }
}

fn field_value_expr(
    field: &syn::Field,
    variant_default_fields: Option<bool>,
    enum_default_fields: Option<bool>,
) -> Result<syn::Expr> {
    let field_default_fields = assoc_default_flag(&field.attrs, false)?;
    let use_default = field_default_fields
        .or(variant_default_fields)
        .or(enum_default_fields)
        .unwrap_or(false);
    if use_default {
        Ok(parse_quote_spanned! { field.span() => ::core::default::Default::default() })
    } else {
        unit_struct_expr(
            &field.ty,
            default_opt_out(
                field_default_fields,
                variant_default_fields,
                enum_default_fields,
            ),
        )
    }
}

enum DefaultOptOut {
    Field,
    Variant,
    Enum,
    Unset,
}

fn default_opt_out(
    field_default_fields: Option<bool>,
    variant_default_fields: Option<bool>,
    enum_default_fields: Option<bool>,
) -> DefaultOptOut {
    if field_default_fields == Some(false) {
        DefaultOptOut::Field
    } else if variant_default_fields == Some(false) {
        DefaultOptOut::Variant
    } else if enum_default_fields == Some(false) {
        DefaultOptOut::Enum
    } else {
        DefaultOptOut::Unset
    }
}

fn unit_struct_expr(ty: &syn::Type, opt_out: DefaultOptOut) -> Result<syn::Expr> {
    let bare = peel_type(ty);
    if let syn::Type::Tuple(tuple) = bare
        && tuple.elems.is_empty()
    {
        return Ok(parse_quote_spanned! { ty.span() => () });
    }
    let syn::Type::Path(type_path) = bare else {
        return Err(Error::new_spanned(ty, unit_struct_required(ty, opt_out)));
    };
    if is_primitive_path(&type_path.path) {
        return Err(Error::new_spanned(ty, unit_struct_required(ty, opt_out)));
    }
    Ok(syn::Expr::Path(syn::ExprPath {
        attrs: Vec::new(),
        qself: type_path.qself.clone(),
        path: type_path.path.clone(),
    }))
}

fn unit_struct_required(ty: &syn::Type, opt_out: DefaultOptOut) -> String {
    let why = match opt_out {
        DefaultOptOut::Field => {
            "this field opts out of `Default` filling with `#[assoc(!default)]`, so"
        }
        DefaultOptOut::Variant => {
            "this variant opts out of `Default` filling with `#[assoc(!default)]`, so"
        }
        DefaultOptOut::Enum => {
            "this enum opts out of `Default` filling with `#[assoc(!default)]`, so"
        }
        DefaultOptOut::Unset => "without `#[assoc(default)]`,",
    };
    format!(
        "{why} this field is constructed by naming its type (`{}`), which must be a unit struct in scope. Opt into `Default::default()` with `#[assoc(default)]` on the field, variant, or enum",
        quote!(#ty)
    )
}

fn peel_type(ty: &syn::Type) -> &syn::Type {
    match ty {
        syn::Type::Group(group) => peel_type(&group.elem),
        syn::Type::Paren(paren) => peel_type(&paren.elem),
        other => other,
    }
}

fn is_primitive_path(path: &syn::Path) -> bool {
    let Some(segment) = path.segments.first() else {
        return false;
    };
    path.leading_colon.is_none()
        && path.segments.len() == 1
        && matches!(segment.arguments, syn::PathArguments::None)
        && matches!(
            segment.ident.to_string().as_str(),
            "bool"
                | "char"
                | "str"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "f16"
                | "f32"
                | "f64"
                | "f128"
                | "usize"
                | "isize"
        )
}

/// A container for a function parsed within a `func` attribute. Note that the
/// span of the `func` atribute is included because the syn nodes were
/// manipulated as a string and have lost therr own span information.
#[derive(Clone)]
struct DeriveFunc {
    vis: syn::Visibility,
    sig: syn::Signature,
    /// The name used to look up associations for this function. This defaults
    /// to the function name but can be overridden with `as <ident>` after the
    /// signature, which is necessary when multiple trait methods share a name
    /// (for example, several `From::from` implementations).
    assoc_name: syn::Ident,
    span: proc_macro2::Span,
    def: Option<proc_macro2::TokenStream>,
}

/// An item parsed from a `func` attribute: either an inherent function or an
/// `impl` block whose method bodies are generated by this macro.
enum DeriveItem {
    Func(DeriveFunc),
    Impl(DeriveImpl),
}

/// A trait or inherent `impl` block parsed from a `func` attribute. The methods
/// are generated in the same way as functions declared directly in a `func`
/// attribute.
struct DeriveImpl {
    unsafety: Option<Token![unsafe]>,
    generics: syn::Generics,
    trait_: Option<(Option<Token![!]>, syn::Path, Token![for])>,
    self_ty: syn::Type,
    funcs: Vec<DeriveFunc>,
}

/// An association. Contains a function ident as well as the actual tokens of
/// the VALUE (not the variant) of the association.
struct Association {
    func: syn::Ident,
    assoc: AssociationType,
}

enum AssociationType {
    Forward(syn::Expr),
    Reverse(syn::Pat),
}

/// For reverse associations, this enum keeps track of wldcard patterns. For
/// forward associations, the value is always set to "None". This is also used
/// to sort reverse associations appropriately. If more complex sorting is to
/// be implemented, updating this enum would be the best way to start.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Wildcard {
    False = 0,
    None = 1,
    True = 2,
}

impl syn::parse::Parse for DeriveFunc {
    /// Parse a function signature from an attribute
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let vis = input.parse::<syn::Visibility>()?;
        let sig = input.parse::<syn::Signature>()?;
        let span = sig.ident.span();
        let assoc_name = if input.peek(Token![as]) {
            input.parse::<Token![as]>()?;
            input.parse::<syn::Ident>()?
        } else {
            sig.ident.clone()
        };
        let def = if input.peek(syn::token::Brace) {
            let block = input.parse::<syn::Block>()?;
            Some(ToTokens::into_token_stream(block))
        } else {
            None
        };
        Ok(DeriveFunc {
            vis,
            sig,
            assoc_name,
            span,
            def,
        })
    }
}

impl syn::parse::Parse for DeriveItem {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let is_impl =
            input.peek(Token![impl]) || (input.peek(Token![unsafe]) && input.peek2(Token![impl]));
        if is_impl {
            Ok(DeriveItem::Impl(input.parse()?))
        } else {
            Ok(DeriveItem::Func(input.parse()?))
        }
    }
}

impl syn::parse::Parse for DeriveImpl {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let unsafety = input.parse::<Option<Token![unsafe]>>()?;
        input.parse::<Token![impl]>()?;
        let mut generics = input.parse::<syn::Generics>()?;
        let bang = input.parse::<Option<Token![!]>>()?;
        let first_path = input.parse::<syn::Path>()?;
        let (trait_, self_ty) = if input.peek(Token![for]) {
            let for_token = input.parse::<Token![for]>()?;
            let self_ty = input.parse::<syn::Type>()?;
            (Some((bang, first_path, for_token)), self_ty)
        } else {
            if let Some(bang) = bang {
                return Err(Error::new(
                    bang.span,
                    "`!` is only allowed in trait implementations",
                ));
            }
            (
                None,
                syn::Type::Path(syn::TypePath {
                    attrs: Vec::new(),
                    qself: None,
                    path: first_path,
                }),
            )
        };
        generics.where_clause = input.parse::<Option<syn::WhereClause>>()?;
        let content;
        braced!(content in input);
        let mut funcs = Vec::new();
        while !content.is_empty() {
            funcs.push(content.parse::<DeriveFunc>()?);
            if content.peek(Token![,]) {
                content.parse::<Token![,]>()?;
            }
        }
        Ok(DeriveImpl {
            unsafety,
            generics,
            trait_,
            self_ty,
            funcs,
        })
    }
}

struct DeriveFuncs(Vec<DeriveItem>);
impl syn::parse::Parse for DeriveFuncs {
    /// Parse a list of function signatures form an attribute
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        input.step(|cursor| {
            if let Some((_, next)) = cursor.token_tree() {
                Ok(((), next))
            } else {
                Err(cursor.error("Missing function signature"))
            }
        })?;
        let content;
        parenthesized!(content in input);
        Ok(Self(
            content
                .parse_terminated(DeriveItem::parse, Token!(,))
                .map(|parsed| parsed.into_iter().collect())?,
        ))
    }
}

/// Used to parse forward associations, which are of form Ident = Expr
struct ForwardAssocTokens(syn::Ident, syn::Expr);
impl syn::parse::Parse for ForwardAssocTokens {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let ident = input.parse()?;
        input.parse::<syn::Token!(=)>()?;
        let expr = input.parse()?;
        Ok(Self(ident, expr))
    }
}

/// Used to parse reverse associations, which are of form Ident = Pat
struct ReverseAssocTokens(syn::Ident, syn::Pat);
impl syn::parse::Parse for ReverseAssocTokens {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let ident = input.parse()?;
        input.parse::<syn::Token!(=)>()?;
        let pat = syn::Pat::parse_multi_with_leading_vert(input)?;
        Ok(Self(ident, pat))
    }
}

impl From<ForwardAssocTokens> for Association {
    fn from(val: ForwardAssocTokens) -> Self {
        Association {
            func: val.0,
            assoc: AssociationType::Forward(val.1),
        }
    }
}

impl From<ReverseAssocTokens> for Association {
    fn from(val: ReverseAssocTokens) -> Self {
        Association {
            func: val.0,
            assoc: AssociationType::Reverse(val.1),
        }
    }
}

impl Association {
    fn get_variant_assocs(variant: &Variant, is_reverse: bool) -> impl Iterator<Item = Self> + '_ {
        variant
            .attrs
            .iter()
            .filter(|assoc_attr| assoc_attr.path().is_ident(ASSOC_ATTR))
            .filter_map(move |attr| {
                if let syn::Meta::List(meta_list) = &attr.meta {
                    let Ok((_, rest)) = split_default_flags(meta_list.tokens.clone()) else {
                        return None;
                    };
                    if rest.is_empty() {
                        return None;
                    }
                    if is_reverse {
                        let parser = Punctuated::<ReverseAssocTokens, Token![,]>::parse_terminated;
                        parser
                            .parse2(rest)
                            .map(|tokens| {
                                tokens
                                    .into_iter()
                                    .map(From::from)
                                    .collect::<Vec<Self>>()
                            })
                            .ok()
                    } else {
                        let parser = Punctuated::<ForwardAssocTokens, Token![,]>::parse_terminated;
                        parser
                            .parse2(rest)
                            .map(|tokens| {
                                tokens
                                    .into_iter()
                                    .map(From::from)
                                    .collect::<Vec<Self>>()
                            })
                            .ok()
                    }
                } else {
                    None
                }
            })
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::impl_macro;

    fn expand(input: syn::DeriveInput) -> Result<String, String> {
        impl_macro(&input)
            .map(|tokens| tokens.to_string())
            .map_err(|err| err.to_string())
    }

    fn normalized(tokens: &str) -> String {
        tokens.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn names_unit_struct_fields_unless_assoc_default_opts_in() {
        let input: syn::DeriveInput = syn::parse_quote! {
            #[func(fn from_tag(tag: u8) -> Self)]
            enum E {
                #[assoc(from_tag = 1)]
                ByName { marker: Marker, nested: other::Marker },
                #[assoc(default, from_tag = 2)]
                ByDefault { n: u8 },
                #[assoc(from_tag = 3)]
                Mixed {
                    marker: Marker,
                    #[assoc(default)]
                    n: u8,
                },
                #[assoc(from_tag = 4)]
                Tuple(Marker, #[assoc(default)] u8),
                #[assoc(from_tag = 5)]
                Generic(Tag<u8>),
                #[assoc(from_tag = 6)]
                Empty { unit: () },
            }
        };
        let output = normalized(&expand(input).unwrap());
        assert!(
            output.contains("1 => Self :: ByName { marker : Marker , nested : other :: Marker }")
        );
        assert!(output.contains(
            "2 => Self :: ByDefault { n : :: core :: default :: Default :: default () }"
        ));
        assert!(output.contains("3 => Self :: Mixed { marker : Marker , n : :: core :: default :: Default :: default () }"));
        assert!(
            output.contains(
                "4 => Self :: Tuple (Marker , :: core :: default :: Default :: default ())"
            )
        );
        assert!(output.contains("5 => Self :: Generic (Tag :: < u8 >)"));
        assert!(output.contains("6 => Self :: Empty { unit : () }"));
    }

    #[test]
    fn narrowest_assoc_default_wins() {
        let input: syn::DeriveInput = syn::parse_quote! {
            #[assoc(default)]
            #[func(fn from_tag(tag: u8) -> Self)]
            enum E {
                #[assoc(from_tag = 1)]
                Inherited(u8),
                #[assoc(from_tag = 2, !default)]
                OptOut { marker: Marker },
                #[assoc(!default, from_tag = 3)]
                FieldOptIn {
                    marker: Marker,
                    #[assoc(default)]
                    n: u8,
                },
                #[assoc(from_tag = 4)]
                FieldOptOut {
                    #[assoc(!default)]
                    marker: Marker,
                    n: u8,
                },
            }
        };
        let output = normalized(&expand(input).unwrap());
        assert!(
            output.contains("1 => Self :: Inherited (:: core :: default :: Default :: default ())")
        );
        assert!(output.contains("2 => Self :: OptOut { marker : Marker }"));
        assert!(output.contains(
            "3 => Self :: FieldOptIn { marker : Marker , n : :: core :: default :: Default :: default () }"
        ));
        assert!(output.contains(
            "4 => Self :: FieldOptOut { marker : Marker , n : :: core :: default :: Default :: default () }"
        ));
    }

    #[test]
    fn rejects_non_unit_struct_fields_without_opt_in() {
        let input: syn::DeriveInput = syn::parse_quote! {
            #[func(fn from_tag(tag: u8) -> Self)]
            enum E {
                #[assoc(from_tag = 1)]
                Bad(u8),
            }
        };
        let err = expand(input).unwrap_err();
        assert!(err.contains("unit struct"), "{err}");
        assert!(err.contains("assoc(default)"), "{err}");

        let input: syn::DeriveInput = syn::parse_quote! {
            #[assoc(default)]
            #[func(fn from_tag(tag: u8) -> Self)]
            enum E {
                #[assoc(!default, from_tag = 1)]
                Bad { text: &'static str },
            }
        };
        let err = expand(input).unwrap_err();
        assert!(err.contains("opts out"), "{err}");
        assert!(err.contains("unit struct"), "{err}");
    }

    #[test]
    fn rejects_duplicate_assoc_default() {
        let input: syn::DeriveInput = syn::parse_quote! {
            #[assoc(default)]
            #[assoc(!default)]
            #[func(fn from_tag(tag: u8) -> Self)]
            enum E {
                #[assoc(from_tag = _)]
                Unit,
            }
        };
        let err = expand(input).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn default_bareword_does_not_consume_default_association() {
        let input: syn::DeriveInput = syn::parse_quote! {
            #[func(fn default(v: u8) -> Option<Self>)]
            enum E {
                #[assoc(default = 1)]
                Unit,
                #[assoc(default, default = 2)]
                WithField { n: u8 },
            }
        };
        let output = normalized(&expand(input).unwrap());
        assert!(output.contains("1 => Some (Self :: Unit)"));
        assert!(output.contains(
            "2 => Some (Self :: WithField { n : :: core :: default :: Default :: default () })"
        ));
    }
}
