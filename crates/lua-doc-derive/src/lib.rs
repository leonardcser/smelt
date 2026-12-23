//! Proc macros that map Rust types to documented Lua ones - see
//! `crates/core/src/lua/lua_type.rs` for the traits and the doc registry that
//! `gen-lua-docs` reads from.
//!
//! `LuaOpts` (option tables) and `LuaAlias` (string enums) emit:
//! - `LuaType` (so the type can show up directly in a `LuaMod::fn_`
//!   sig as e.g. `opts: smelt.buf.ExtmarkOpts?` instead of `opts:
//!   table?`).
//! - `LuaTypeTuple` for single-arg use (so `|_, opts: ExtmarkOpts|`
//!   compiles without wrapping the closure's arg in a 1-tuple).
//! - `mlua::FromLua` so the closure receives a fully decoded value.
//!
//! `LuaRecord` is the return side of `LuaOpts`: a struct Lua receives as a table.
//!
//! The `LuaType` impl pushes the decl into the doc registry the first
//! time `lua_type()` runs - i.e. as soon as a `LuaMod::fn_` site
//! references the type. No central "declare" step needed; declaration
//! follows usage.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{parse_macro_input, Attribute, Data, DeriveInput, Expr, Lit, Meta, Type};

#[proc_macro_derive(LuaOpts, attributes(lua))]
pub fn derive_lua_opts(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_lua_opts(&input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// A struct returned to Lua as a table of its fields: `IntoLua` and `LuaType`.
/// `None` fields are absent. It is a documented class with a
/// `#[lua(name = "...")]`, else its type is written out where it is used.
/// `#[lua(ty = "...")]` narrows a field's documented type.
#[proc_macro_derive(LuaRecord, attributes(lua))]
pub fn derive_lua_record(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_lua_record(&input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

#[proc_macro_derive(LuaAlias, attributes(lua))]
pub fn derive_lua_alias(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_lua_alias(&input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

// ── shared helpers ────────────────────────────────────────────────────

/// Read the `#[lua(name = "...")]` attribute. Returns `None` when
/// missing; defaults are applied by callers.
fn lua_name_attr(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    lua_string_attr(attrs, "name")
}

/// Read the `#[lua(mirror = "path::to::Enum")]` attribute on a
/// `LuaAlias`-derived enum. When set, the macro emits a pair of
/// `From` impls between the Lua enum and the mirrored enum, expecting
/// matching variant identifiers.
fn lua_mirror_attr(attrs: &[Attribute]) -> syn::Result<Option<syn::Path>> {
    let Some(raw) = lua_string_attr(attrs, "mirror")? else {
        return Ok(None);
    };
    let parsed: syn::Path = syn::parse_str(&raw)?;
    Ok(Some(parsed))
}

fn lua_string_attr(attrs: &[Attribute], key: &str) -> syn::Result<Option<String>> {
    for attr in attrs {
        if !attr.path().is_ident("lua") {
            continue;
        }
        let nested = attr.parse_args_with(
            syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
        )?;
        for meta in nested {
            if let Meta::NameValue(nv) = meta {
                if nv.path.is_ident(key) {
                    if let syn::Expr::Lit(syn::ExprLit {
                        lit: Lit::Str(lit_str),
                        ..
                    }) = nv.value
                    {
                        return Ok(Some(lit_str.value()));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// `#[lua(default)]` on a struct field: missing key in Lua falls back
/// to `Default::default()`. Implies optional in the Lua-side type.
fn has_lua_default(attrs: &[Attribute]) -> bool {
    has_lua_path_flag(attrs, "default")
}

/// `#[lua(rest)]` on a `LuaOpts` field: collect every key not consumed
/// by the struct's named fields into a `HashMap<String, V>` (the field's
/// declared type). Surfaces in the LuaCATS class as `[string]: V`.
fn has_lua_rest(attrs: &[Attribute]) -> bool {
    has_lua_path_flag(attrs, "rest")
}

fn has_lua_path_flag(attrs: &[Attribute], key: &str) -> bool {
    for attr in attrs {
        if !attr.path().is_ident("lua") {
            continue;
        }
        if let Ok(nested) = attr
            .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        {
            for meta in nested {
                if matches!(&meta, Meta::Path(p) if p.is_ident(key)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Concatenate every `#[doc = "..."]` line on an item into a single
/// string. Whitespace at the start of each line is trimmed and joined
/// with spaces - keeps `--- ` Lua-comment output flat.
fn doc_string(attrs: &[Attribute]) -> String {
    let mut out = String::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta {
            if let Expr::Lit(syn::ExprLit {
                lit: Lit::Str(s), ..
            }) = &nv.value
            {
                let line = s.value();
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(trimmed);
                }
            }
        }
    }
    out
}

/// Detect `Option<X>` and return the inner `X` if so. Used to peel
/// optionality out of a struct field's type.
fn unwrap_option(ty: &Type) -> Option<&Type> {
    if let Type::Path(tp) = ty {
        let last = tp.path.segments.last()?;
        if last.ident != "Option" {
            return None;
        }
        if let syn::PathArguments::AngleBracketed(args) = &last.arguments {
            if let Some(syn::GenericArgument::Type(inner)) = args.args.first() {
                return Some(inner);
            }
        }
    }
    None
}

/// The Lua key of a struct field: its `rename`, else its name.
fn lua_field_name(field: &syn::Field) -> syn::Result<String> {
    Ok(lua_string_attr(&field.attrs, "rename")?.unwrap_or_else(|| {
        // `r#` raw identifiers print as `r#override`; strip the prefix
        // so the Lua-side key matches the user-facing form.
        let name = field.ident.as_ref().unwrap().to_string();
        name.strip_prefix("r#").map(str::to_string).unwrap_or(name)
    }))
}

fn named_fields(
    input: &DeriveInput,
) -> syn::Result<&syn::punctuated::Punctuated<syn::Field, syn::Token![,]>> {
    match &input.data {
        Data::Struct(syn::DataStruct {
            fields: syn::Fields::Named(fields),
            ..
        }) => Ok(&fields.named),
        _ => Err(syn::Error::new_spanned(
            &input.ident,
            "only structs with named fields are supported",
        )),
    }
}

/// The `LuaClassField` of a struct field. `lua_ty` replaces the type derived
/// from the Rust one, without its `Option`.
fn class_field(
    name: &str,
    ty: &Type,
    optional: bool,
    doc: &str,
    lua_ty: Option<String>,
) -> TokenStream2 {
    let ty = match lua_ty {
        Some(ty) => quote! { ::std::string::String::from(#ty) },
        None => {
            let ty = unwrap_option(ty).unwrap_or(ty);
            quote! { <#ty as ::smelt_core::lua::lua_type::LuaType>::lua_type() }
        }
    };
    quote! {
        ::smelt_core::lua::lua_type::LuaClassField {
            name: #name,
            ty: #ty,
            optional: #optional,
            doc: #doc,
        }
    }
}

/// `LuaType` for a struct documented as class `lua_name`, which records the
/// class when it runs.
fn class_type(input: &DeriveInput, lua_name: &str, fields: &[TokenStream2]) -> TokenStream2 {
    let ident = &input.ident;
    let doc = doc_string(&input.attrs);
    quote! {
        impl ::smelt_core::lua::lua_type::LuaType for #ident {
            fn lua_type() -> ::std::string::String {
                ::smelt_core::lua::doc::record_class(::smelt_core::lua::lua_type::LuaClassDecl {
                    name: #lua_name,
                    doc: #doc,
                    visibility: ::smelt_core::lua::doc::visibility_for_type(#lua_name),
                    fields: ::std::vec![ #( #fields ),* ],
                });
                ::std::string::String::from(#lua_name)
            }
        }
    }
}

// ── LuaRecord ────────────────────────────────────────────────────────

fn expand_lua_record(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let ident = &input.ident;
    let mut fields = Vec::new();
    let mut writes = Vec::new();
    for field in named_fields(input)? {
        let name = lua_field_name(field)?;
        let member = &field.ident;
        fields.push(class_field(
            &name,
            &field.ty,
            unwrap_option(&field.ty).is_some(),
            &doc_string(&field.attrs),
            lua_string_attr(&field.attrs, "ty")?,
        ));
        writes.push(quote! { __row.raw_set(#name, self.#member)?; });
    }
    let class = match lua_name_attr(&input.attrs)? {
        Some(name) => class_type(input, &name, &fields),
        None => quote! {
            impl ::smelt_core::lua::lua_type::LuaType for #ident {
                fn lua_type() -> ::std::string::String {
                    ::smelt_core::lua::lua_type::inline_class(&[ #( #fields ),* ])
                }
            }
        },
    };
    let len = writes.len();
    Ok(quote! {
        #class

        impl ::mlua::IntoLua for #ident {
            fn into_lua(self, __lua: &::mlua::Lua) -> ::mlua::Result<::mlua::Value> {
                let __row = __lua.create_table_with_capacity(0, #len)?;
                #( #writes )*
                ::std::result::Result::Ok(::mlua::Value::Table(__row))
            }
        }
    })
}

// ── LuaOpts ──────────────────────────────────────────────────────────

fn expand_lua_opts(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let struct_ident = &input.ident;
    let lua_name = lua_name_attr(&input.attrs)?
        .ok_or_else(|| syn::Error::new_spanned(struct_ident, "#[lua(name = \"...\")] required"))?;

    let fields = named_fields(input)?;

    let mut field_descs = Vec::new();
    let mut from_lua_field_reads = Vec::new();
    let mut named_keys: Vec<String> = Vec::new();
    let mut rest_field: Option<(syn::Ident, Type, String)> = None;
    for f in fields {
        let fname = f.ident.as_ref().unwrap();
        let fname_str = lua_field_name(f)?;
        let fdoc = doc_string(&f.attrs);

        if has_lua_rest(&f.attrs) {
            if rest_field.is_some() {
                return Err(syn::Error::new_spanned(
                    f,
                    "#[derive(LuaOpts)] only supports one #[lua(rest)] field",
                ));
            }
            let t = &f.ty;
            // Inner V for `HashMap<String, V>` - used as the index-signature
            // value type in the LuaCATS render.
            let value_ty_expr = quote! {
                <#t as ::smelt_core::lua::lua_type::LuaType>::lua_type()
            };
            // Render as `[string]` in the LuaClassField table - the
            // emitter treats this name as a LuaCATS index signature
            // (`---@field [string] V`).
            field_descs.push(quote! {
                ::smelt_core::lua::lua_type::LuaClassField {
                    name: "[string]",
                    ty: {
                        let __raw = #value_ty_expr;
                        // Strip the outer `table<string, …>` so the
                        // index-signature line reads `[string]: V`.
                        let trimmed = __raw
                            .strip_prefix("table<string, ")
                            .and_then(|s| s.strip_suffix('>'))
                            .map(::std::string::ToString::to_string)
                            .unwrap_or(__raw);
                        trimmed
                    },
                    optional: true,
                    doc: #fdoc,
                }
            });
            rest_field = Some((fname.clone(), f.ty.clone(), fname_str));
            continue;
        }

        named_keys.push(fname_str.clone());
        let lua_default = has_lua_default(&f.attrs);
        let inner_opt = unwrap_option(&f.ty);
        let optional = inner_opt.is_some() || lua_default;
        field_descs.push(class_field(&fname_str, &f.ty, optional, &fdoc, None));

        let read = if let Some(inner) = inner_opt {
            quote! {
                #fname: ::smelt_core::lua::options::field::<::std::option::Option<#inner>, _>(&__t, #fname_str, #lua_name)?
            }
        } else if lua_default {
            let t = &f.ty;
            quote! {
                #fname: ::smelt_core::lua::options::field::<::std::option::Option<#t>, _>(&__t, #fname_str, #lua_name)?
                    .unwrap_or_default()
            }
        } else {
            let t = &f.ty;
            quote! { #fname: ::smelt_core::lua::options::field::<#t, _>(&__t, #fname_str, #lua_name)? }
        };
        from_lua_field_reads.push(read);
    }

    let unknown_check = if rest_field.is_none() {
        quote! {
            ::smelt_core::lua::options::validate_keys(&__t, &[ #( #named_keys ),* ], #lua_name)?;
        }
    } else {
        quote! {}
    };
    let has_regular_fields = !from_lua_field_reads.is_empty();
    let rest_read = match rest_field {
        Some((fname, ty, _)) => {
            quote! {
                #fname: {
                    let mut __rest = <#ty as ::std::default::Default>::default();
                    let __known: &[&str] = &[ #( #named_keys ),* ];
                    for __pair in __t.clone().pairs::<::std::string::String, ::mlua::Value>() {
                        let (__k, __v) = __pair?;
                        if __known.contains(&__k.as_str()) {
                            continue;
                        }
                        let __decoded = ::mlua::FromLua::from_lua(__v, __lua)?;
                        __rest.insert(__k, __decoded);
                    }
                    __rest
                }
            }
        }
        None => quote! {},
    };
    let trailing_comma = if has_regular_fields && !rest_read.is_empty() {
        quote! { , }
    } else {
        quote! {}
    };

    let class = class_type(input, &lua_name, &field_descs);
    Ok(quote! {
        #class

        impl ::smelt_core::lua::lua_type::LuaTypeTuple for #struct_ident {
            const ARITY: usize = 1;
            fn lua_param_list(param_names: &[&'static str]) -> ::std::string::String {
                let name = param_names.first().copied().unwrap_or("arg1");
                ::std::format!(
                    "{}: {}",
                    name,
                    <Self as ::smelt_core::lua::lua_type::LuaType>::lua_type()
                )
            }
        }

        impl ::mlua::FromLua for #struct_ident {
            fn from_lua(__value: ::mlua::Value, __lua: &::mlua::Lua) -> ::mlua::Result<Self> {
                let __t: ::mlua::Table = ::mlua::FromLua::from_lua(__value, __lua)?;
                #unknown_check
                ::std::result::Result::Ok(Self {
                    #( #from_lua_field_reads ),*
                    #trailing_comma
                    #rest_read
                })
            }
        }
    })
}

// ── LuaAlias ─────────────────────────────────────────────────────────

fn expand_lua_alias(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let enum_ident = &input.ident;
    let lua_name = lua_name_attr(&input.attrs)?
        .ok_or_else(|| syn::Error::new_spanned(enum_ident, "#[lua(name = \"...\")] required"))?;
    let alias_doc = doc_string(&input.attrs);
    let mirror_path = lua_mirror_attr(&input.attrs)?;

    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            enum_ident,
            "#[derive(LuaAlias)] only supports enums",
        ));
    };

    let mut variants = Vec::new();
    let mut from_arms = Vec::new();
    let mut into_arms = Vec::new();
    let mut mirror_idents = Vec::new();
    for v in &data.variants {
        if !matches!(v.fields, syn::Fields::Unit) {
            return Err(syn::Error::new_spanned(
                v,
                "#[derive(LuaAlias)] requires unit-only variants",
            ));
        }
        let vident = &v.ident;
        let lua_string = lua_string_attr(&v.attrs, "rename")?.unwrap_or_else(|| {
            // Default rename: snake_case the variant name.
            let mut out = String::new();
            for (i, ch) in vident.to_string().chars().enumerate() {
                if ch.is_ascii_uppercase() {
                    if i != 0 {
                        out.push('_');
                    }
                    out.push(ch.to_ascii_lowercase());
                } else {
                    out.push(ch);
                }
            }
            out
        });
        variants.push(quote! { #lua_string });
        from_arms.push(quote! { #lua_string => ::std::result::Result::Ok(Self::#vident) });
        into_arms.push(quote! { Self::#vident => #lua_string });
        mirror_idents.push(vident.clone());
    }

    let mirror_impls = mirror_path.map(|mirror| {
        let idents = &mirror_idents;
        quote! {
            impl ::std::convert::From<#mirror> for #enum_ident {
                fn from(v: #mirror) -> Self {
                    match v {
                        #( #mirror::#idents => Self::#idents, )*
                    }
                }
            }

            impl ::std::convert::From<#enum_ident> for #mirror {
                fn from(v: #enum_ident) -> Self {
                    match v {
                        #( #enum_ident::#idents => #mirror::#idents, )*
                    }
                }
            }
        }
    });

    Ok(quote! {
        impl ::smelt_core::lua::lua_type::LuaType for #enum_ident {
            fn lua_type() -> ::std::string::String {
                ::smelt_core::lua::doc::record_alias(::smelt_core::lua::lua_type::LuaAliasDecl {
                    name: #lua_name,
                    doc: #alias_doc,
                    visibility: ::smelt_core::lua::doc::visibility_for_type(#lua_name),
                    variants: ::std::vec![ #( #variants ),* ],
                    open: false,
                });
                ::std::string::String::from(#lua_name)
            }
        }

        impl ::smelt_core::lua::lua_type::LuaTypeTuple for #enum_ident {
            const ARITY: usize = 1;
            fn lua_param_list(param_names: &[&'static str]) -> ::std::string::String {
                let name = param_names.first().copied().unwrap_or("arg1");
                ::std::format!(
                    "{}: {}",
                    name,
                    <Self as ::smelt_core::lua::lua_type::LuaType>::lua_type()
                )
            }
        }

        impl ::mlua::FromLua for #enum_ident {
            fn from_lua(__value: ::mlua::Value, __lua: &::mlua::Lua) -> ::mlua::Result<Self> {
                let __s: ::std::string::String = ::mlua::FromLua::from_lua(__value, __lua)?;
                match __s.as_str() {
                    #( #from_arms , )*
                    other => ::std::result::Result::Err(::mlua::Error::FromLuaConversionError {
                        from: "string",
                        to: ::std::string::String::from(stringify!(#enum_ident)),
                        message: ::std::option::Option::Some(::std::format!(
                            "unknown variant `{}` for {}", other, #lua_name
                        )),
                    }),
                }
            }
        }

        impl ::mlua::IntoLua for #enum_ident {
            fn into_lua(self, __lua: &::mlua::Lua) -> ::mlua::Result<::mlua::Value> {
                let __s: &'static str = match self {
                    #( #into_arms , )*
                };
                ::mlua::IntoLua::into_lua(__s, __lua)
            }
        }

        #mirror_impls
    })
}
