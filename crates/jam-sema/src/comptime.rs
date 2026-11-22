/*
 * Copyright (c) 2026-present Raphael Amorim
 *
 * This file is part of jam.
 * Licensed under the Apache License, Version 2.0 with LLVM Exceptions.
 */

//! Compile-time evaluation (`comp` / `cfn`): folds AST expressions to
//! [`ComptimeValue`]s and interprets `comp` statement bodies. Any failure
//! (runtime-dependent value, unsupported op, type mismatch) folds to
//! [`ComptimeValue::None`] — the evaluator never panics; callers that require
//! a fold use [`ComptimeEvaluator::eval_required`], which diagnoses instead.
//!
//! All integer arithmetic uses wrapping ops — comptime ints follow the
//! target's unsigned-wraparound / 2's-complement semantics (and debug builds
//! must not panic on overflow).

use std::collections::HashMap;

use float128::quad_to_target_as_double;
use jam_core::diag::{Diagnostics, SrcLoc};
use jam_core::index::{ExtraIdx, NodeIdx, StringIdx, TypeIdx};
use jam_syntax::ast_flat::{
    AstNode, AstTag, BinOp, NodeStore, StringPool, TypeKind, TypePool, UnaryOp,
};

use crate::target::Os;

/// A value known at compile time. `None` is the failure / "not foldable" state.
#[derive(Clone, Debug, PartialEq)]
pub enum ComptimeValue {
    None,
    Int {
        bits: u64,
        width: u16,
        is_signed: bool,
    },
    Float {
        value: f64,
        width: u16,
    },
    Bool(bool),
    Str(StringIdx),
    Type(TypeIdx),
    Aggregate(Vec<ComptimeValue>),
}

impl ComptimeValue {
    pub fn is_none(&self) -> bool {
        matches!(self, ComptimeValue::None)
    }
    pub fn is_int(&self) -> bool {
        matches!(self, ComptimeValue::Int { .. })
    }
    pub fn is_bool(&self) -> bool {
        matches!(self, ComptimeValue::Bool(_))
    }
    pub fn is_str(&self) -> bool {
        matches!(self, ComptimeValue::Str(_))
    }
    pub fn is_type(&self) -> bool {
        matches!(self, ComptimeValue::Type(_))
    }

    /// Sign-extend an Int payload to `i64` from its bit-width so `i8(-1)`
    /// reads back as -1 (not 255). Non-Int returns 0.
    pub fn as_i64(&self) -> i64 {
        match *self {
            ComptimeValue::Int {
                bits,
                width,
                is_signed,
            } => {
                let mut b = bits;
                if is_signed && width < 64 {
                    let sign_bit = 1u64 << (width - 1);
                    if b & sign_bit != 0 {
                        let mask = !((1u64 << width) - 1);
                        b |= mask;
                    }
                }
                b as i64
            }
            _ => 0,
        }
    }

    /// Mask an Int payload to its bit-width so over-wide patterns can't leak.
    /// `i8(-1)` and `u8(255)` both return 0xFF. Non-Int returns 0.
    pub fn as_u64(&self) -> u64 {
        match *self {
            ComptimeValue::Int { bits, width, .. } => {
                if width >= 64 {
                    bits
                } else {
                    bits & ((1u64 << width) - 1)
                }
            }
            _ => 0,
        }
    }
}

/// A lexically-scoped map of name -> [`ComptimeValue`], as a stack of frames:
/// push on block entry, pop on exit; inner bindings shadow outer ones.
#[derive(Clone, Debug, Default)]
pub struct ComptimeScope {
    frames: Vec<HashMap<String, ComptimeValue>>,
    /// Names looked up and not found, so a caller can bind them on demand
    /// (a destructured import's const) and evaluate again.
    misses: std::cell::RefCell<Vec<String>>,
    /// Whether misses are recorded (only for a fold that asks for them).
    log_misses: bool,
}

impl ComptimeScope {
    pub fn new() -> ComptimeScope {
        ComptimeScope {
            frames: vec![HashMap::new()],
            misses: std::cell::RefCell::new(Vec::new()),
            log_misses: false,
        }
    }

    /// A scope that records the names looked up without a binding (see
    /// [`ComptimeScope::take_misses`]).
    pub fn logging_misses() -> ComptimeScope {
        ComptimeScope {
            log_misses: true,
            ..ComptimeScope::new()
        }
    }

    /// Enter a nested scope.
    pub fn push(&mut self) {
        self.frames.push(HashMap::new());
    }

    /// Leave the innermost scope.
    pub fn pop(&mut self) {
        self.frames.pop();
    }

    /// Declare a new local in the innermost frame; shadows any parent binding.
    pub fn bind(&mut self, name: impl Into<String>, value: ComptimeValue) {
        self.frames
            .last_mut()
            .expect("scope has at least one frame")
            .insert(name.into(), value);
    }

    /// Walk inner->outer; mutate the frame where `name` was first bound. Returns
    /// false if `name` isn't bound anywhere.
    pub fn set(&mut self, name: &str, value: ComptimeValue) -> bool {
        for frame in self.frames.iter_mut().rev() {
            if let Some(slot) = frame.get_mut(name) {
                *slot = value;
                return true;
            }
        }
        false
    }

    /// Read; walks inner->outer. `None` if unbound.
    pub fn lookup(&self, name: &str) -> Option<&ComptimeValue> {
        for frame in self.frames.iter().rev() {
            if let Some(v) = frame.get(name) {
                return Some(v);
            }
        }
        if self.log_misses {
            self.misses.borrow_mut().push(name.to_string());
        }
        None
    }

    /// The names looked up without a binding since the last call.
    pub fn take_misses(&self) -> Vec<String> {
        std::mem::take(&mut *self.misses.borrow_mut())
    }

    /// Copy every visible binding (outer->inner, inner shadows) into `dst`'s
    /// innermost frame. Lets a per-module seed cache replay a computed-const
    /// fixpoint into a fresh scope without re-evaluating initializers.
    pub fn copy_bindings_into(&self, dst: &mut ComptimeScope) {
        for frame in &self.frames {
            for (k, v) in frame {
                dst.bind(k.clone(), v.clone());
            }
        }
    }
}

/// Outcome of executing a statement or block.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExecResult {
    /// Executed normally; keep going.
    Continue,
    /// A `return` was hit; caller propagates upward.
    Returned,
    /// A `break` was hit; the innermost loop stops.
    Break,
    /// A `continue` was hit; the innermost loop starts its next iteration.
    NextIteration,
    /// A loop / recursive call exceeded the iteration cap.
    IterationCap,
    /// Unrecoverable failure (diagnostic already pushed).
    Error,
}

/// The canonical 64-bit pattern of a `width`-bit integer: truncated to its
/// width, then sign-extended when signed. Every typed result goes through
/// this, so a `u8` wraps at 8 bits and two values of one type compare by
/// their bits.
fn norm_int(bits: u64, width: u16, is_signed: bool) -> u64 {
    if width >= 64 {
        return bits;
    }
    let mask = (1u64 << width) - 1;
    let low = bits & mask;
    if is_signed && (low >> (width - 1)) & 1 == 1 {
        low | !mask
    } else {
        low
    }
}

/// `u8`, `i32`, ...
fn int_type_name(width: u16, is_signed: bool) -> String {
    format!("{}{width}", if is_signed { "i" } else { "u" })
}

impl ComptimeValue {
    /// The mathematical value of an integer.
    fn exact_int(&self) -> Option<i128> {
        match *self {
            ComptimeValue::Int { is_signed, .. } => Some(if is_signed {
                self.as_i64() as i128
            } else {
                self.as_u64() as i128
            }),
            _ => None,
        }
    }

    /// This integer as a `width`-bit value of the given signedness, when it
    /// fits there exactly. `None` for a non-integer or a value out of range.
    pub fn coerce_int(&self, width: u16, is_signed: bool) -> Option<ComptimeValue> {
        let v = self.exact_int()?;
        let (min, max) = if is_signed {
            (-(1i128 << (width - 1)), (1i128 << (width - 1)) - 1)
        } else {
            (0, (1i128 << width) - 1)
        };
        (v >= min && v <= max).then_some(ComptimeValue::Int {
            bits: norm_int(v as i64 as u64, width, is_signed),
            width,
            is_signed,
        })
    }

    /// This integer as stored into a variable of the given integer type:
    /// the low bits, read with the variable's signedness. That is where
    /// narrow arithmetic wraps (`v = v + 100` on a `u8`), and it keeps a
    /// `u64` unsigned and an `i64` signed whatever was computed for it.
    fn stored_as(&self, width: u16, is_signed: bool) -> ComptimeValue {
        self.cast_int(width, is_signed)
            .unwrap_or_else(|| self.clone())
    }

    /// `as` between integer types: keep the low bits, reinterpret.
    fn cast_int(&self, width: u16, is_signed: bool) -> Option<ComptimeValue> {
        let bits = match *self {
            ComptimeValue::Int { is_signed: s, .. } => {
                if s {
                    self.as_i64() as u64
                } else {
                    self.as_u64()
                }
            }
            ComptimeValue::Bool(b) => b as u64,
            _ => return None,
        };
        Some(ComptimeValue::Int {
            bits: norm_int(bits, width, is_signed),
            width,
            is_signed,
        })
    }
}

/// `(width, signed)` of a builtin integer type; `None` for anything else
/// (aliases and type parameters are left alone).
fn declared_int(types: &TypePool, ty: TypeIdx) -> Option<(u16, bool)> {
    if ty.is_none() {
        return None;
    }
    let k = types.get(ty);
    (k.kind == TypeKind::Int).then_some((k.a as u16, k.b != 0))
}

/// Give a compile-time value the declared type `ty` of the parameter or
/// variable it is bound to. Only builtin integer types are applied; any
/// other declaration leaves the value as it is. An integer that does not fit
/// its declared type is an error, described in the `Err`.
///
/// A value used to keep whatever shape it folded with (64 bits, unsigned
/// unless negative) however it was declared, so an `i32` holding 2 was
/// unsigned and `v - 3` wrapped to 2^64 - 1, and a `u8` never wrapped at
/// 8 bits.
pub fn apply_declared_type(
    types: &TypePool,
    v: ComptimeValue,
    ty: TypeIdx,
) -> Result<ComptimeValue, String> {
    if !v.is_int() {
        return Ok(v);
    }
    let Some((width, is_signed)) = declared_int(types, ty) else {
        return Ok(v);
    };
    v.coerce_int(width, is_signed).ok_or_else(|| {
        format!(
            "value {} does not fit `{}`",
            v.exact_int().unwrap_or(0),
            int_type_name(width, is_signed)
        )
    })
}

/// Bind an argument to a parameter of declared type `ty`. A literal written
/// at the call must fit the parameter, as at run time (`f(300)` into a `u8`
/// is an error). A computed argument is stored the way an assignment stores
/// it: `g(a - 1)` with a `u32` 0 passes 4294967295, as the same call does at
/// run time, not the 64-bit wrap of the subtraction.
pub fn bind_argument(
    types: &TypePool,
    v: ComptimeValue,
    ty: TypeIdx,
    plain_literal: bool,
) -> Result<ComptimeValue, String> {
    if plain_literal {
        return apply_declared_type(types, v, ty);
    }
    Ok(match declared_int(types, ty) {
        Some((width, is_signed)) if v.is_int() => v.stored_as(width, is_signed),
        _ => v,
    })
}

/// Whether `idx` is a number literal, possibly negated.
pub fn is_plain_literal(nodes: &NodeStore, idx: NodeIdx) -> bool {
    let n = *nodes.get(idx);
    n.tag == AstTag::NumberLit
        || (n.tag == AstTag::UnaryOp && nodes.get(NodeIdx::new(n.lhs)).tag == AstTag::NumberLit)
}

/// Fold `a op b` for two 64-bit operands of different signedness, each
/// given as `(bits, is_signed)`.
///
/// Neither operand's sign can be trusted to be a type: the unsigned one may
/// be a literal, the signed one an `i32` that merely happens to be signed.
/// So the result is computed exactly and takes the sign its VALUE needs: a
/// result that fits `i64` is signed (`2 - 5` is -3), one in 2^63..2^64 is
/// unsigned (`1 << 63` with an `i32` count, a `u64` times a small `i32`),
/// and one outside both wraps to 64 bits like any other arithmetic here.
/// A shift by a negative count, or a division by zero, does not fold.
fn fold_mixed_sign(op: BinOp, l: (u64, bool), r: (u64, bool)) -> ComptimeValue {
    let exact = |(bits, signed): (u64, bool)| -> i128 {
        if signed {
            bits as i64 as i128
        } else {
            bits as i128
        }
    };
    let (x, y) = (exact(l), exact(r));
    let result = |v: i128| {
        let (bits, is_signed) = if v >= i64::MIN as i128 && v <= i64::MAX as i128 {
            (v as i64 as u64, true)
        } else if v >= 0 && v <= u64::MAX as i128 {
            (v as u64, false)
        } else {
            (v as u64, true)
        };
        ComptimeValue::Int {
            bits,
            width: 64,
            is_signed,
        }
    };
    // Bit patterns: unsigned if either operand needs all 64 bits unsigned.
    let pattern = |bits: u64| {
        let unsigned = (!l.1 && l.0 > i64::MAX as u64) || (!r.1 && r.0 > i64::MAX as u64);
        ComptimeValue::Int {
            bits,
            width: 64,
            is_signed: !unsigned,
        }
    };
    match op {
        BinOp::Add => result(x + y),
        BinOp::Sub => result(x - y),
        BinOp::Mul => result(x.wrapping_mul(y)),
        BinOp::Div if y != 0 => result(x / y),
        BinOp::Mod if y != 0 => result(x % y),
        BinOp::BitAnd => pattern(l.0 & r.0),
        BinOp::BitOr => pattern(l.0 | r.0),
        BinOp::BitXor => pattern(l.0 ^ r.0),
        // The count wraps at 64 like every other shift here.
        BinOp::Shl if y >= 0 => result(x << (y as u32 & 63)),
        BinOp::Shr if y >= 0 => result(x >> (y as u32 & 63)),
        BinOp::Eq => ComptimeValue::Bool(x == y),
        BinOp::Ne => ComptimeValue::Bool(x != y),
        BinOp::Lt => ComptimeValue::Bool(x < y),
        BinOp::Le => ComptimeValue::Bool(x <= y),
        BinOp::Gt => ComptimeValue::Bool(x > y),
        BinOp::Ge => ComptimeValue::Bool(x >= y),
        _ => ComptimeValue::None,
    }
}

/// Sink for `@`-emit intrinsics inside a `cfn` body.
pub trait CompEmitter {
    fn handle_at_call(
        &mut self,
        name: &str,
        args: &[ComptimeValue],
        diags: &mut Diagnostics,
        loc: &SrcLoc,
    ) -> ExecResult;
}

/// Resolves a comptime call `name(args)` to a value (how one `cfn` calls
/// another, and how a `cfn` appears in a `[N]u8` length position). Returns
/// `None` when `name` isn't comptime-evaluable or the body fails to fold.
pub trait CompCallResolver {
    fn resolve_call(
        &mut self,
        name: &str,
        args: &[ComptimeValue],
        diags: &mut Diagnostics,
        loc: &SrcLoc,
    ) -> ComptimeValue;
}

/// The call context threaded through evaluation: optional emit/resolve hooks,
/// the diagnostics sink, the call-site location, and the host OS for target
/// predicates. The host OS is injected (rather than queried from LLVM) so the
/// evaluator stays LLVM-free and unit-testable; the driver supplies it from
/// `jam_llvm::default_target_triple`.
pub struct CompCtx<'c> {
    pub resolver: Option<&'c mut dyn CompCallResolver>,
    pub emitter: Option<&'c mut dyn CompEmitter>,
    pub diags: Option<&'c mut Diagnostics>,
    pub loc: SrcLoc,
    pub host_os: Os,
}

impl<'c> CompCtx<'c> {
    /// A context with no hooks and no diagnostics sink (peephole folding).
    pub fn bare(host_os: Os) -> CompCtx<'c> {
        CompCtx {
            resolver: None,
            emitter: None,
            diags: None,
            loc: SrcLoc::new("", 0),
            host_os,
        }
    }

    fn push_err(&mut self, msg: impl Into<String>) {
        let loc = self.loc.clone();
        if let Some(d) = self.diags.as_deref_mut() {
            d.error(loc, msg);
        }
    }
}

/// Default iteration cap for `comp while` / recursive `cfn`.
pub const DEFAULT_ITER_CAP: u32 = 10_000;

/// Folds AST expression nodes to compile-time values and interprets `comp`
/// statement bodies. Captures the shared pools at construction; reads bindings
/// from a caller-supplied scope per invocation.
pub struct ComptimeEvaluator<'a> {
    nodes: &'a NodeStore,
    strings: &'a StringPool,
    types: &'a TypePool,
    /// The declared return type of the function whose body is being run, so
    /// `return` gives the result that type (`NONE` when there is none).
    return_type: TypeIdx,
    /// How many loops enclose the statement being executed, so a `break` or
    /// `continue` with no loop around it is an error, not a silent stop.
    loop_depth: std::cell::Cell<u32>,
}

impl<'a> ComptimeEvaluator<'a> {
    pub fn new(
        nodes: &'a NodeStore,
        strings: &'a StringPool,
        types: &'a TypePool,
    ) -> ComptimeEvaluator<'a> {
        ComptimeEvaluator {
            nodes,
            strings,
            types,
            return_type: TypeIdx::NONE,
            loop_depth: std::cell::Cell::new(0),
        }
    }

    /// The same evaluator, running a function body that returns `ty`.
    pub fn returning(mut self, ty: TypeIdx) -> Self {
        self.return_type = ty;
        self
    }

    fn str_text(&self, id: u32) -> String {
        String::from_utf8_lossy(&self.strings.get(StringIdx::new(id))).into_owned()
    }

    /// Try to fold `expr` to a value. Returns `None` on any failure.
    pub fn eval(&self, expr: NodeIdx, scope: &ComptimeScope, ctx: &mut CompCtx) -> ComptimeValue {
        if expr.is_none() {
            return ComptimeValue::None;
        }
        let n = *self.nodes.get(expr);
        match n.tag {
            AstTag::NumberLit => self.eval_number_lit(&n),
            AstTag::BoolLit => ComptimeValue::Bool(n.lhs != 0),
            AstTag::StringLit => ComptimeValue::Str(StringIdx::new(n.lhs)),
            AstTag::Variable => self.eval_variable(&n, scope),
            AstTag::UnaryOp => self.eval_unary_op(&n, scope, ctx),
            AstTag::BinaryOp => self.eval_binary_op(&n, scope, ctx),
            AstTag::Index => self.eval_index(&n, scope, ctx),
            AstTag::MemberAccess => self.eval_member_access(&n, scope, ctx),
            AstTag::AtCall => self.eval_at_call(&n, scope, ctx),
            AstTag::Call => self.eval_call(&n, scope, ctx),
            // `x as T` to a builtin integer type: lhs = operand, rhs = type.
            AstTag::AsCast => {
                let v = self.eval(NodeIdx::new(n.lhs), scope, ctx);
                let k = self.types.get(TypeIdx::new(n.rhs));
                if k.kind == TypeKind::Int {
                    v.cast_int(k.a as u16, k.b != 0)
                        .unwrap_or(ComptimeValue::None)
                } else {
                    ComptimeValue::None
                }
            }
            // Operator/construct we don't fold yet — None keeps optional-fold
            // callers silent; eval_required turns it into a diagnostic.
            _ => ComptimeValue::None,
        }
    }

    /// Same, but pushes a diagnostic + returns `None` when the expression can't
    /// be folded.
    pub fn eval_required(
        &self,
        expr: NodeIdx,
        scope: &ComptimeScope,
        ctx: &mut CompCtx,
    ) -> ComptimeValue {
        let v = self.eval(expr, scope, ctx);
        if v.is_none() {
            ctx.push_err("expression cannot be evaluated at compile time");
        }
        v
    }

    fn eval_number_lit(&self, n: &AstNode) -> ComptimeValue {
        let is_neg = n.flags & 1 != 0;
        let is_float = n.flags & 2 != 0;
        if is_float {
            let mut v = if n.flags & 4 != 0 {
                let ei = n.lhs;
                let quad = [
                    self.nodes.get_extra(ExtraIdx::new(ei)),
                    self.nodes.get_extra(ExtraIdx::new(ei + 1)),
                    self.nodes.get_extra(ExtraIdx::new(ei + 2)),
                    self.nodes.get_extra(ExtraIdx::new(ei + 3)),
                ];
                quad_to_target_as_double(&quad, false)
            } else {
                let bits = (n.lhs as u64) | ((n.rhs as u64) << 32);
                f64::from_bits(bits)
            };
            if is_neg {
                v = -v;
            }
            return ComptimeValue::Float {
                value: v,
                width: 64,
            };
        }
        let bits = (n.lhs as u64) | ((n.rhs as u64) << 32);
        // Default integer width: u64 (or i64 if negative); kept full-width to
        // preserve precision during folding.
        if is_neg {
            let signed_bits = (bits as i64).wrapping_neg() as u64;
            ComptimeValue::Int {
                bits: signed_bits,
                width: 64,
                is_signed: true,
            }
        } else {
            ComptimeValue::Int {
                bits,
                width: 64,
                is_signed: false,
            }
        }
    }

    fn eval_variable(&self, n: &AstNode, scope: &ComptimeScope) -> ComptimeValue {
        let name = self.str_text(n.lhs);
        scope.lookup(&name).cloned().unwrap_or(ComptimeValue::None)
    }

    fn eval_unary_op(
        &self,
        n: &AstNode,
        scope: &ComptimeScope,
        ctx: &mut CompCtx,
    ) -> ComptimeValue {
        let v = self.eval(NodeIdx::new(n.lhs), scope, ctx);
        if v.is_none() {
            return v;
        }
        let op = unary_op_from_u8(n.op);
        match op {
            UnaryOp::Neg => match v {
                // Negation is arithmetic, so it is done at 64 bits like the
                // rest: minus a `u8` 5 is -5 until it is stored somewhere.
                ComptimeValue::Int { .. } => {
                    let neg = (v.exact_int().unwrap_or(0) as i64).wrapping_neg();
                    ComptimeValue::Int {
                        bits: neg as u64,
                        width: 64,
                        is_signed: true,
                    }
                }
                ComptimeValue::Float { value, width } => ComptimeValue::Float {
                    value: -value,
                    width,
                },
                _ => ComptimeValue::None,
            },
            UnaryOp::LogNot => match v {
                ComptimeValue::Bool(b) => ComptimeValue::Bool(!b),
                _ => ComptimeValue::None,
            },
            UnaryOp::BitNot => match v {
                ComptimeValue::Int {
                    bits,
                    width,
                    is_signed,
                } => ComptimeValue::Int {
                    bits: norm_int(!bits, width, is_signed),
                    width,
                    is_signed,
                },
                _ => ComptimeValue::None,
            },
            UnaryOp::Invalid => ComptimeValue::None,
        }
    }

    fn eval_binary_op(
        &self,
        n: &AstNode,
        scope: &ComptimeScope,
        ctx: &mut CompCtx,
    ) -> ComptimeValue {
        let op = bin_op_from_u8(n.op);
        let lhs = NodeIdx::new(n.lhs);
        let rhs = NodeIdx::new(n.rhs);

        // Short-circuit LogAnd / LogOr.
        if op == BinOp::LogAnd || op == BinOp::LogOr {
            let l = self.eval(lhs, scope, ctx);
            let lb = match l {
                ComptimeValue::Bool(b) => b,
                _ => return ComptimeValue::None,
            };
            if op == BinOp::LogAnd && !lb {
                return ComptimeValue::Bool(false);
            }
            if op == BinOp::LogOr && lb {
                return ComptimeValue::Bool(true);
            }
            let r = self.eval(rhs, scope, ctx);
            return match r {
                ComptimeValue::Bool(b) => ComptimeValue::Bool(b),
                _ => ComptimeValue::None,
            };
        }

        let l = self.eval(lhs, scope, ctx);
        if l.is_none() {
            return l;
        }
        let r = self.eval(rhs, scope, ctx);
        if r.is_none() {
            return r;
        }

        // Any two integers compare by their mathematical values, whatever
        // their widths and signs: a `u8` byte against 300, an `i32` against
        // a `u64`.
        if let (Some(x), Some(y)) = (l.exact_int(), r.exact_int()) {
            match op {
                BinOp::Eq => return ComptimeValue::Bool(x == y),
                BinOp::Ne => return ComptimeValue::Bool(x != y),
                BinOp::Lt => return ComptimeValue::Bool(x < y),
                BinOp::Le => return ComptimeValue::Bool(x <= y),
                BinOp::Gt => return ComptimeValue::Bool(x > y),
                BinOp::Ge => return ComptimeValue::Bool(x >= y),
                _ => {}
            }
        }
        // Arithmetic is done at 64 bits on exact values, whatever the
        // operands' types; a narrow type only takes effect where a value is
        // stored, passed, returned or cast. Computing at a narrow operand's
        // type instead would need to know that the other operand is a
        // literal and not a `u64`, and the two cannot be told apart here.
        // (A comp value is typed by where it is used, so `a + b` on two `u8`
        // comp parameters is 400 for 200 + 200, as in a runtime position.)
        let widen = |v: ComptimeValue| match v {
            ComptimeValue::Int {
                width, is_signed, ..
            } if width < 64 => v.coerce_int(64, is_signed).unwrap_or(v),
            _ => v,
        };
        let (l, r) = (widen(l), widen(r));

        // Integer arithmetic / bitwise.
        if let (
            ComptimeValue::Int {
                bits: a,
                width: lw0,
                is_signed: ls,
            },
            ComptimeValue::Int {
                bits: b,
                width: rw0,
                is_signed: rs,
            },
        ) = (&l, &r)
        {
            let (a, b) = (*a, *b);
            let (mut lw, mut rw) = (*lw0, *rw0);
            let (ls, rs) = (*ls, *rs);
            // A signed operand meeting an unsigned one (`x + 1` with a
            // negative `x`, a `u64` shifted by an `i32`) used not to fold at
            // all. Same-sign arithmetic is untouched: unsigned values wrap
            // as at run time, and so do signed ones.
            if ls != rs && lw == 64 && rw == 64 {
                return fold_mixed_sign(op, (a, ls), (b, rs));
            }
            let is_comparison = matches!(
                op,
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
            );
            if lw != rw {
                if !is_comparison || ls != rs {
                    return ComptimeValue::None;
                }
                // Widen the narrower operand (comparisons only).
                if lw < rw {
                    lw = rw;
                } else {
                    rw = lw;
                }
            }
            if ls != rs {
                return ComptimeValue::None;
            }
            let _ = rw;
            let w = lw;
            let sgn = ls;
            let mk = |bits: u64| ComptimeValue::Int {
                bits: norm_int(bits, w, sgn),
                width: w,
                is_signed: sgn,
            };
            return match op {
                BinOp::Add => mk(a.wrapping_add(b)),
                BinOp::Sub => mk(a.wrapping_sub(b)),
                BinOp::Mul => mk(a.wrapping_mul(b)),
                BinOp::Div => {
                    if b == 0 {
                        ComptimeValue::None
                    } else if sgn {
                        mk((a as i64).wrapping_div(b as i64) as u64)
                    } else {
                        mk(a.wrapping_div(b))
                    }
                }
                BinOp::Mod => {
                    if b == 0 {
                        ComptimeValue::None
                    } else if sgn {
                        mk((a as i64).wrapping_rem(b as i64) as u64)
                    } else {
                        mk(a.wrapping_rem(b))
                    }
                }
                BinOp::BitAnd => mk(a & b),
                BinOp::BitOr => mk(a | b),
                BinOp::BitXor => mk(a ^ b),
                BinOp::Shl => mk(a.wrapping_shl(b as u32)),
                BinOp::Shr => {
                    if sgn {
                        mk((a as i64).wrapping_shr(b as u32) as u64)
                    } else {
                        mk(a.wrapping_shr(b as u32))
                    }
                }
                BinOp::Eq => ComptimeValue::Bool(a == b),
                BinOp::Ne => ComptimeValue::Bool(a != b),
                BinOp::Lt => ComptimeValue::Bool(if sgn { (a as i64) < (b as i64) } else { a < b }),
                BinOp::Le => ComptimeValue::Bool(if sgn {
                    (a as i64) <= (b as i64)
                } else {
                    a <= b
                }),
                BinOp::Gt => ComptimeValue::Bool(if sgn { (a as i64) > (b as i64) } else { a > b }),
                BinOp::Ge => ComptimeValue::Bool(if sgn {
                    (a as i64) >= (b as i64)
                } else {
                    a >= b
                }),
                _ => ComptimeValue::None,
            };
        }

        // String equality (format-string field-name matching).
        if let (ComptimeValue::Str(ls), ComptimeValue::Str(rs)) = (&l, &r) {
            let eq = ls == rs;
            return match op {
                BinOp::Eq => ComptimeValue::Bool(eq),
                BinOp::Ne => ComptimeValue::Bool(!eq),
                _ => ComptimeValue::None,
            };
        }

        // Bool equality.
        if let (ComptimeValue::Bool(lb), ComptimeValue::Bool(rb)) = (&l, &r) {
            return match op {
                BinOp::Eq => ComptimeValue::Bool(lb == rb),
                BinOp::Ne => ComptimeValue::Bool(lb != rb),
                _ => ComptimeValue::None,
            };
        }

        // Type equality — the linchpin of `comp if (@TypeOf(arg) == i32)`.
        if let (ComptimeValue::Type(lt), ComptimeValue::Type(rt)) = (&l, &r) {
            let eq = lt == rt;
            return match op {
                BinOp::Eq => ComptimeValue::Bool(eq),
                BinOp::Ne => ComptimeValue::Bool(!eq),
                _ => ComptimeValue::None,
            };
        }

        ComptimeValue::None
    }

    fn eval_member_access(
        &self,
        n: &AstNode,
        scope: &ComptimeScope,
        ctx: &mut CompCtx,
    ) -> ComptimeValue {
        let member = self.str_text(n.rhs);
        let base = self.eval(NodeIdx::new(n.lhs), scope, ctx);
        if base.is_none() {
            return base;
        }
        if let ComptimeValue::Str(s) = base
            && member == "length"
        {
            let len = self.strings.get(s).len() as u64;
            return ComptimeValue::Int {
                bits: len,
                width: 64,
                is_signed: false,
            };
        }
        ComptimeValue::None
    }

    fn eval_index(&self, n: &AstNode, scope: &ComptimeScope, ctx: &mut CompCtx) -> ComptimeValue {
        let base = self.eval(NodeIdx::new(n.lhs), scope, ctx);
        if base.is_none() {
            return base;
        }
        let idx = self.eval(NodeIdx::new(n.rhs), scope, ctx);
        if !idx.is_int() {
            return ComptimeValue::None;
        }
        let i = idx.as_u64();
        match base {
            ComptimeValue::Str(s) => {
                let bytes = self.strings.get(s);
                if i as usize >= bytes.len() {
                    return ComptimeValue::None;
                }
                ComptimeValue::Int {
                    bits: bytes[i as usize] as u64,
                    width: 8,
                    is_signed: false,
                }
            }
            ComptimeValue::Aggregate(fields) => {
                if i as usize >= fields.len() {
                    return ComptimeValue::None;
                }
                fields[i as usize].clone()
            }
            _ => ComptimeValue::None,
        }
    }

    fn eval_call(&self, n: &AstNode, scope: &ComptimeScope, ctx: &mut CompCtx) -> ComptimeValue {
        // Only direct calls fold (flags bit 0 = indirect method on a runtime
        // value). Direct form: lhs = callee StringIdx, rhs = ExtraIdx ->
        // [argCount, arg0, ...].
        if n.flags & 1 != 0 {
            return ComptimeValue::None;
        }
        if ctx.resolver.is_none() {
            return ComptimeValue::None;
        }
        let name = self.str_text(n.lhs);
        let extra = n.rhs;
        let arg_count = self.nodes.get_extra(ExtraIdx::new(extra));
        let mut arg_vals = Vec::with_capacity(arg_count as usize);
        for i in 0..arg_count {
            let arg_idx = NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 1 + i)));
            let v = self.eval(arg_idx, scope, ctx);
            if v.is_none() {
                ctx.push_err(format!(
                    "argument #{i} to comptime call `{name}` is not a compile-time constant"
                ));
                return ComptimeValue::None;
            }
            arg_vals.push(v);
        }
        // Now invoke the resolver with disjoint borrows of resolver + diags.
        let loc = ctx.loc.clone();
        let mut dummy = Diagnostics::new();
        let resolver = ctx.resolver.as_deref_mut().expect("resolver present");
        let diags = ctx.diags.as_deref_mut().unwrap_or(&mut dummy);
        resolver.resolve_call(&name, &arg_vals, diags, &loc)
    }

    fn eval_at_call(&self, n: &AstNode, scope: &ComptimeScope, ctx: &mut CompCtx) -> ComptimeValue {
        // No-arg / type-arg intrinsics (flags bit 0 clear). The target-OS
        // predicates fold to a comptime bool so `comp if (@isDarwin())` works.
        if n.flags & 1 == 0 {
            let iname = self.str_text(n.lhs);
            if iname == "isDarwin"
                || iname == "isLinux"
                || iname == "isWindows"
                || iname == "isUnix"
            {
                let os = ctx.host_os;
                let v = match iname.as_str() {
                    "isDarwin" => os == Os::MacOs,
                    "isLinux" => os == Os::Linux,
                    "isWindows" => os == Os::Windows,
                    // isUnix
                    _ => os == Os::MacOs || os == Os::Linux || os == Os::FreeBsd,
                };
                return ComptimeValue::Bool(v);
            }
            return ComptimeValue::None;
        }

        // Expr-arg multi-form: rhs = ExtraIdx -> [argCount, arg0, ...].
        let extra = n.rhs;
        let arg_count = self.nodes.get_extra(ExtraIdx::new(extra));
        let mut arg_vals = Vec::with_capacity(arg_count as usize);
        for i in 0..arg_count {
            let arg_idx = NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 1 + i)));
            let v = self.eval(arg_idx, scope, ctx);
            if v.is_none() {
                ctx.push_err(format!(
                    "@-emit argument must be a compile-time constant (arg #{i})"
                ));
                return ComptimeValue::None;
            }
            arg_vals.push(v);
        }

        if ctx.emitter.is_none() {
            // No emitter installed — running outside a cfn dispatcher context.
            return ComptimeValue::None;
        }
        let name = self.str_text(n.lhs);
        let loc = ctx.loc.clone();
        let mut dummy = Diagnostics::new();
        let emitter = ctx.emitter.as_deref_mut().expect("emitter present");
        let diags = ctx.diags.as_deref_mut().unwrap_or(&mut dummy);
        // Emit-style intrinsics return Continue on success; errors surface via
        // pushed diagnostics. @-emit produces side effects, not values.
        let _ = emitter.handle_at_call(&name, &arg_vals, diags, &loc);
        ComptimeValue::None
    }

    /// Execute a statement, mutating `scope` for var-decls/assignments and
    /// recursing for control flow. `iter_counter` is incremented per loop
    /// iteration; exceeding `iter_cap` returns [`ExecResult::IterationCap`].
    /// `out_return` receives a `return EXPR;` value if one fires.
    #[allow(clippy::too_many_arguments)]
    pub fn exec_stmt(
        &self,
        stmt: NodeIdx,
        scope: &mut ComptimeScope,
        iter_counter: &mut u32,
        iter_cap: u32,
        out_return: &mut ComptimeValue,
        ctx: &mut CompCtx,
    ) -> ExecResult {
        if stmt.is_none() {
            return ExecResult::Continue;
        }
        let n = *self.nodes.get(stmt);
        match n.tag {
            AstTag::VarDecl => {
                // extra: [name StringIdx, type TypeIdx, init NodeIdx]
                let extra = n.lhs;
                let name_id = self.nodes.get_extra(ExtraIdx::new(extra));
                let init_idx = NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 2)));
                let v = self.eval(init_idx, scope, ctx);
                if v.is_none() {
                    ctx.push_err("comp var-decl initializer must be a compile-time-known value");
                    return ExecResult::Error;
                }
                let name = self.str_text(name_id);
                let declared = TypeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 1)));
                // A plain literal must fit its declared type, as at run
                // time; a computed value is stored the way an assignment
                // stores it.
                let literal = is_plain_literal(self.nodes, init_idx);
                let v = match bind_argument(self.types, v, declared, literal) {
                    Ok(v) => v,
                    Err(why) => {
                        ctx.push_err(format!("comp `{name}`: {why}"));
                        return ExecResult::Error;
                    }
                };
                scope.bind(name, v);
                ExecResult::Continue
            }
            AstTag::Assign => {
                let target = *self.nodes.get(NodeIdx::new(n.lhs));
                if target.tag != AstTag::Variable {
                    ctx.push_err(
                        "comp assignment target must be a bare variable (member-access / index \
                         targets are not supported in v1)",
                    );
                    return ExecResult::Error;
                }
                let name = self.str_text(target.lhs);
                let v = self.eval(NodeIdx::new(n.rhs), scope, ctx);
                if v.is_none() {
                    ctx.push_err("comp assignment value must be a compile-time-known value");
                    return ExecResult::Error;
                }
                // A variable keeps its type across assignments.
                let v = match scope.lookup(&name) {
                    Some(&ComptimeValue::Int {
                        width, is_signed, ..
                    }) => v.stored_as(width, is_signed),
                    _ => v,
                };
                if !scope.set(&name, v) {
                    ctx.push_err(format!(
                        "assignment to undeclared variable `{name}` (declare with `var` first)"
                    ));
                    return ExecResult::Error;
                }
                ExecResult::Continue
            }
            AstTag::IfNode => {
                let extra = n.rhs;
                let then_count = self.nodes.get_extra(ExtraIdx::new(extra));
                let else_count = self.nodes.get_extra(ExtraIdx::new(extra + 1));
                let c = self.eval(NodeIdx::new(n.lhs), scope, ctx);
                let cb = match c {
                    ComptimeValue::Bool(b) => b,
                    _ => {
                        ctx.push_err("comp `if` condition must fold to bool");
                        return ExecResult::Error;
                    }
                };
                let stmts: Vec<NodeIdx> = if cb {
                    (0..then_count)
                        .map(|i| NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 2 + i))))
                        .collect()
                } else {
                    (0..else_count)
                        .map(|i| {
                            NodeIdx::new(
                                self.nodes
                                    .get_extra(ExtraIdx::new(extra + 2 + then_count + i)),
                            )
                        })
                        .collect()
                };
                scope.push();
                let r = self.exec_block(&stmts, scope, iter_counter, iter_cap, out_return, ctx);
                scope.pop();
                r
            }
            AstTag::WhileNode => {
                let extra = n.rhs;
                let body_count = self.nodes.get_extra(ExtraIdx::new(extra));
                let body: Vec<NodeIdx> = (0..body_count)
                    .map(|i| NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 1 + i))))
                    .collect();
                loop {
                    let c = self.eval(NodeIdx::new(n.lhs), scope, ctx);
                    let cb = match c {
                        ComptimeValue::Bool(b) => b,
                        _ => {
                            ctx.push_err("comp `while` condition must fold to bool");
                            return ExecResult::Error;
                        }
                    };
                    if !cb {
                        break;
                    }
                    *iter_counter += 1;
                    if *iter_counter > iter_cap {
                        ctx.push_err(format!(
                            "comp evaluation iteration cap ({iter_cap}) exceeded — possible \
                             infinite loop"
                        ));
                        return ExecResult::IterationCap;
                    }
                    let r =
                        self.exec_loop_body(&body, scope, iter_counter, iter_cap, out_return, ctx);
                    match r {
                        ExecResult::Continue | ExecResult::NextIteration => {}
                        ExecResult::Break => break,
                        _ => return r,
                    }
                }
                ExecResult::Continue
            }
            AstTag::ForNode => self.exec_for(&n, scope, iter_counter, iter_cap, out_return, ctx),
            AstTag::Break | AstTag::Continue => {
                let word = if n.tag == AstTag::Break {
                    "break"
                } else {
                    "continue"
                };
                if self.loop_depth.get() == 0 {
                    ctx.push_err(format!("comp `{word}` outside a loop"));
                    return ExecResult::Error;
                }
                if n.tag == AstTag::Break {
                    ExecResult::Break
                } else {
                    ExecResult::NextIteration
                }
            }
            AstTag::Return => {
                let val_idx = NodeIdx::new(n.lhs);
                if val_idx.is_none() {
                    *out_return = ComptimeValue::None;
                } else {
                    let v = self.eval(val_idx, scope, ctx);
                    if v.is_none() {
                        ctx.push_err("comp `return` expression must fold to a value");
                        return ExecResult::Error;
                    }
                    // The result has the declared return type, stored like
                    // any other value: a `u8` returned from a `u64` function
                    // is a u64 to the caller, and `x + 1` returned as `u32`
                    // wraps at 32 bits as it does at run time.
                    let literal = is_plain_literal(self.nodes, val_idx);
                    *out_return = match bind_argument(self.types, v, self.return_type, literal) {
                        Ok(v) => v,
                        Err(why) => {
                            ctx.push_err(format!("comp `return`: {why}"));
                            return ExecResult::Error;
                        }
                    };
                }
                ExecResult::Returned
            }
            _ => {
                // Expression statement: evaluate and discard.
                let _ = self.eval(stmt, scope, ctx);
                ExecResult::Continue
            }
        }
    }

    /// Execute a `for` loop. `for x in start:end` counts a half-open integer
    /// range, both bounds read once, as the runtime loop does; `for x in v`
    /// walks the bytes of a string (or the elements of an aggregate value). A `for`
    /// statement used to fall through to the expression-statement default and
    /// was skipped without a word, so a `cfn` that summed with `for` returned
    /// its initial value.
    #[allow(clippy::too_many_arguments)]
    fn exec_for(
        &self,
        n: &AstNode,
        scope: &mut ComptimeScope,
        iter_counter: &mut u32,
        iter_cap: u32,
        out_return: &mut ComptimeValue,
        ctx: &mut CompCtx,
    ) -> ExecResult {
        // extra: [var, start, end, bodyCount, body..]; op 1 walks an
        // iterable held in the `start` slot.
        let extra = n.lhs;
        let var = self.str_text(self.nodes.get_extra(ExtraIdx::new(extra)));
        let start_idx = NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 1)));
        let end_idx = NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 2)));
        let body_count = self.nodes.get_extra(ExtraIdx::new(extra + 3));
        let body: Vec<NodeIdx> = (0..body_count)
            .map(|i| NodeIdx::new(self.nodes.get_extra(ExtraIdx::new(extra + 4 + i))))
            .collect();

        // What to walk: a list of elements, or a range kept as (first, count)
        // so a long range costs nothing up front.
        let mut elements: Vec<ComptimeValue> = Vec::new();
        let mut range: Option<(i128, i128, u16, bool)> = None;
        if n.op == 1 {
            match self.eval(start_idx, scope, ctx) {
                ComptimeValue::Str(s) => {
                    elements = self
                        .strings
                        .get(s)
                        .iter()
                        .map(|&b| ComptimeValue::Int {
                            bits: b as u64,
                            width: 8,
                            is_signed: false,
                        })
                        .collect();
                }
                ComptimeValue::Aggregate(fields) => elements = fields,
                _ => {
                    ctx.push_err(
                        "comp `for x in v` needs a compile-time string or aggregate to walk",
                    );
                    return ExecResult::Error;
                }
            }
        } else {
            let start = self.eval(start_idx, scope, ctx);
            let end = self.eval(end_idx, scope, ctx);
            let (
                ComptimeValue::Int {
                    width: sw,
                    is_signed: ss,
                    ..
                },
                ComptimeValue::Int {
                    width: ew,
                    is_signed: es,
                    ..
                },
            ) = (&start, &end)
            else {
                ctx.push_err("comp `for` bounds must fold to integers");
                return ExecResult::Error;
            };
            // Two bounds of one type count in that type; otherwise the index
            // is 64 bits wide and signed if either bound is, like the
            // arithmetic that meets it in the body.
            let (width, is_signed) = if sw == ew && ss == es {
                (*sw, *ss)
            } else {
                (64, *ss || *es)
            };
            let exact = |v: &ComptimeValue, signed: bool| {
                if signed {
                    v.as_i64() as i128
                } else {
                    v.as_u64() as i128
                }
            };
            let lo = exact(&start, *ss);
            let hi = exact(&end, *es);
            range = Some((lo, (hi - lo).max(0), width, is_signed));
        }

        // A range keeps its index in `cur`, like the runtime loop's slot: the
        // body may assign to the loop variable, and the step starts from
        // whatever it left there.
        let mut cur: i128 = match range {
            Some((lo, _, _, _)) => lo,
            None => 0,
        };
        let end: i128 = match range {
            Some((lo, count, _, _)) => lo + count,
            None => elements.len() as i128,
        };
        while cur < end {
            *iter_counter += 1;
            if *iter_counter > iter_cap {
                ctx.push_err(format!(
                    "comp evaluation iteration cap ({iter_cap}) exceeded — possible infinite loop"
                ));
                return ExecResult::IterationCap;
            }
            let item = match range {
                Some((_, _, width, is_signed)) => ComptimeValue::Int {
                    bits: norm_int(cur as i64 as u64, width, is_signed),
                    width,
                    is_signed,
                },
                None => elements[cur as usize].clone(),
            };
            scope.push();
            scope.bind(var.clone(), item);
            let r = self.exec_loop_body(&body, scope, iter_counter, iter_cap, out_return, ctx);
            if let (Some((_, _, _, is_signed)), Some(v)) = (range, scope.lookup(&var))
                && v.is_int()
            {
                cur = if is_signed {
                    v.as_i64() as i128
                } else {
                    v.as_u64() as i128
                };
            }
            scope.pop();
            cur += 1;
            match r {
                ExecResult::Continue | ExecResult::NextIteration => {}
                ExecResult::Break => break,
                _ => return r,
            }
        }
        ExecResult::Continue
    }

    /// Run one iteration of a loop body in its own scope, counted as inside
    /// a loop for `break`/`continue`.
    #[allow(clippy::too_many_arguments)]
    fn exec_loop_body(
        &self,
        body: &[NodeIdx],
        scope: &mut ComptimeScope,
        iter_counter: &mut u32,
        iter_cap: u32,
        out_return: &mut ComptimeValue,
        ctx: &mut CompCtx,
    ) -> ExecResult {
        self.loop_depth.set(self.loop_depth.get() + 1);
        scope.push();
        let r = self.exec_block(body, scope, iter_counter, iter_cap, out_return, ctx);
        scope.pop();
        self.loop_depth.set(self.loop_depth.get() - 1);
        r
    }

    /// Execute a sequence of statements; returns the first non-`Continue` result.
    #[allow(clippy::too_many_arguments)]
    pub fn exec_block(
        &self,
        stmts: &[NodeIdx],
        scope: &mut ComptimeScope,
        iter_counter: &mut u32,
        iter_cap: u32,
        out_return: &mut ComptimeValue,
        ctx: &mut CompCtx,
    ) -> ExecResult {
        for &s in stmts {
            let r = self.exec_stmt(s, scope, iter_counter, iter_cap, out_return, ctx);
            if r != ExecResult::Continue {
                return r;
            }
        }
        ExecResult::Continue
    }
}

fn bin_op_from_u8(op: u8) -> BinOp {
    match op {
        1 => BinOp::Add,
        2 => BinOp::Sub,
        3 => BinOp::Mul,
        4 => BinOp::Div,
        5 => BinOp::Mod,
        6 => BinOp::BitAnd,
        7 => BinOp::BitOr,
        8 => BinOp::BitXor,
        9 => BinOp::Shl,
        10 => BinOp::Shr,
        11 => BinOp::LogAnd,
        12 => BinOp::LogOr,
        13 => BinOp::Eq,
        14 => BinOp::Ne,
        15 => BinOp::Lt,
        16 => BinOp::Le,
        17 => BinOp::Gt,
        18 => BinOp::Ge,
        _ => BinOp::Invalid,
    }
}

fn unary_op_from_u8(op: u8) -> UnaryOp {
    match op {
        1 => UnaryOp::Neg,
        2 => UnaryOp::LogNot,
        3 => UnaryOp::BitNot,
        _ => UnaryOp::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jam_syntax::ast_flat::NodeStore;

    fn num(s: &mut NodeStore, val: u64, neg: bool) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::NumberLit,
            op: 0,
            flags: if neg { 1 } else { 0 },
            main_token: 0,
            lhs: (val & 0xFFFF_FFFF) as u32,
            rhs: (val >> 32) as u32,
        })
    }
    fn boollit(s: &mut NodeStore, b: bool) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::BoolLit,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: if b { 1 } else { 0 },
            rhs: 0,
        })
    }
    fn var(s: &mut NodeStore, name_id: u32) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::Variable,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: name_id,
            rhs: 0,
        })
    }
    fn binop(s: &mut NodeStore, op: BinOp, l: NodeIdx, r: NodeIdx) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::BinaryOp,
            op: op as u8,
            flags: 0,
            main_token: 0,
            lhs: l.raw(),
            rhs: r.raw(),
        })
    }

    fn eval1(store: &NodeStore, node: NodeIdx) -> ComptimeValue {
        let sp = StringPool::new();
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(store, &sp, &tp);
        let scope = ComptimeScope::new();
        let mut ctx = CompCtx::bare(Os::Linux);
        ev.eval(node, &scope, &mut ctx)
    }

    #[test]
    fn unsigned_add_and_mul() {
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 2, false), num(&mut s, 3, false));
        let add = binop(&mut s, BinOp::Add, a, b);
        let (c, d) = (num(&mut s, 6, false), num(&mut s, 7, false));
        let mul = binop(&mut s, BinOp::Mul, c, d);
        assert_eq!(
            eval1(&s, add),
            ComptimeValue::Int {
                bits: 5,
                width: 64,
                is_signed: false
            }
        );
        assert_eq!(
            eval1(&s, mul),
            ComptimeValue::Int {
                bits: 42,
                width: 64,
                is_signed: false
            }
        );
    }

    #[test]
    fn unsigned_subtraction_wraps() {
        // 7 - 10 on u64 wraps to 2^64 - 3; would panic with a plain `-` in
        // Rust debug.
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 7, false), num(&mut s, 10, false));
        let sub = binop(&mut s, BinOp::Sub, a, b);
        let v = eval1(&s, sub);
        assert_eq!(
            v,
            ComptimeValue::Int {
                bits: 7u64.wrapping_sub(10),
                width: 64,
                is_signed: false
            }
        );
        assert_eq!(v.as_i64(), -3);
    }

    #[test]
    fn unsigned_division() {
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 10, false), num(&mut s, 3, false));
        let div = binop(&mut s, BinOp::Div, a, b);
        assert_eq!(
            eval1(&s, div),
            ComptimeValue::Int {
                bits: 3,
                width: 64,
                is_signed: false
            }
        );
    }

    #[test]
    fn division_by_zero_is_none() {
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 10, false), num(&mut s, 0, false));
        let div = binop(&mut s, BinOp::Div, a, b);
        assert!(eval1(&s, div).is_none());
    }

    #[test]
    fn signed_negative_add_and_compare() {
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 6, true), num(&mut s, 2, true)); // -6, -2 (signed)
        let add = binop(&mut s, BinOp::Add, a, b);
        let r = eval1(&s, add);
        assert!(matches!(
            r,
            ComptimeValue::Int {
                is_signed: true,
                ..
            }
        ));
        assert_eq!(r.as_i64(), -8);

        let (c, d) = (num(&mut s, 6, true), num(&mut s, 2, true));
        let lt = binop(&mut s, BinOp::Lt, c, d); // -6 < -2 (signed) => true
        assert_eq!(eval1(&s, lt), ComptimeValue::Bool(true));
    }

    #[test]
    fn unsigned_comparison() {
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 5, false), num(&mut s, 10, false));
        let lt = binop(&mut s, BinOp::Lt, a, b);
        assert_eq!(eval1(&s, lt), ComptimeValue::Bool(true));
    }

    #[test]
    fn mixed_signedness_untyped_arithmetic_is_signed() {
        // 5 + -6: two untyped (64-bit) operands of different signs compute
        // as signed. This used to be None, so a cfn given a negative
        // argument could not add to it.
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, 5, false), num(&mut s, 6, true));
        let add = binop(&mut s, BinOp::Add, a, b);
        let v = eval1(&s, add);
        assert_eq!(
            v,
            ComptimeValue::Int {
                bits: (-1i64) as u64,
                width: 64,
                is_signed: true
            }
        );
        // ...and compare as signed.
        let lt = binop(&mut s, BinOp::Lt, b, a);
        assert_eq!(eval1(&s, lt), ComptimeValue::Bool(true));
    }

    #[test]
    fn mixed_signedness_result_takes_the_sign_it_needs() {
        // i64::MAX - -1 is 2^63: it does not fit i64, so it is unsigned,
        // not a wrap to i64::MIN. A shift by a negative count does not fold.
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, i64::MAX as u64, false), num(&mut s, 1, true));
        let sub = binop(&mut s, BinOp::Sub, a, b);
        assert_eq!(
            eval1(&s, sub),
            ComptimeValue::Int {
                bits: 1u64 << 63,
                width: 64,
                is_signed: false
            }
        );
        let eight = num(&mut s, 8, false);
        let shr = binop(&mut s, BinOp::Shr, eight, b);
        assert!(eval1(&s, shr).is_none());
    }

    #[test]
    fn mixed_signedness_with_a_huge_unsigned_stays_unsigned() {
        // An unsigned operand past i64::MAX has no signed reading: the sum
        // is computed on the bits and stays unsigned. u64::MAX + -6.
        let mut s = NodeStore::new();
        let (a, b) = (num(&mut s, u64::MAX, false), num(&mut s, 6, true));
        let add = binop(&mut s, BinOp::Add, a, b);
        assert_eq!(
            eval1(&s, add),
            ComptimeValue::Int {
                bits: u64::MAX - 6,
                width: 64,
                is_signed: false
            }
        );
    }

    #[test]
    fn logor_short_circuits_without_evaluating_rhs() {
        // `true || <unbound var>` folds to true without touching the rhs
        // (which would otherwise be None).
        let sp = StringPool::new();
        let xid = sp.intern(b"missing").raw();
        let mut s = NodeStore::new();
        let lhs = boollit(&mut s, true);
        let rhs = var(&mut s, xid);
        let or = binop(&mut s, BinOp::LogOr, lhs, rhs);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let scope = ComptimeScope::new();
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(or, &scope, &mut ctx), ComptimeValue::Bool(true));
    }

    #[test]
    fn exec_if_then_returns() {
        let mut s = NodeStore::new();
        let val = num(&mut s, 42, false);
        let ret = s.add_node(AstNode {
            tag: AstTag::Return,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: val.raw(),
            rhs: 0,
        });
        let cond = boollit(&mut s, true);
        // IfNode extra: [thenCount, elseCount, then0...]
        let extra = s.reserve_extra(3);
        s.set_extra(extra, 1);
        s.set_extra(ExtraIdx::new(extra.raw() + 1), 0);
        s.set_extra(ExtraIdx::new(extra.raw() + 2), ret.raw());
        let if_node = s.add_node(AstNode {
            tag: AstTag::IfNode,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: cond.raw(),
            rhs: extra.raw(),
        });

        let sp = StringPool::new();
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        let mut counter = 0u32;
        let mut out = ComptimeValue::None;
        let mut ctx = CompCtx::bare(Os::Linux);
        let r = ev.exec_stmt(
            if_node,
            &mut scope,
            &mut counter,
            DEFAULT_ITER_CAP,
            &mut out,
            &mut ctx,
        );
        assert_eq!(r, ExecResult::Returned);
        assert_eq!(
            out,
            ComptimeValue::Int {
                bits: 42,
                width: 64,
                is_signed: false
            }
        );
    }

    #[test]
    fn exec_while_loop_counts_to_three() {
        // comp var i = 0; while (i < 3) { i = i + 1; }  -> i == 3
        let sp = StringPool::new();
        let iid = sp.intern(b"i").raw();
        let mut s = NodeStore::new();

        // var i = 0
        let zero = num(&mut s, 0, false);
        let vd_extra = s.reserve_extra(3);
        s.set_extra(vd_extra, iid); // name
        s.set_extra(ExtraIdx::new(vd_extra.raw() + 1), 0); // type slot (ignored)
        s.set_extra(ExtraIdx::new(vd_extra.raw() + 2), zero.raw()); // init
        let vardecl = s.add_node(AstNode {
            tag: AstTag::VarDecl,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: vd_extra.raw(),
            rhs: 0,
        });

        // while cond: i < 3
        let vi_c = var(&mut s, iid);
        let three = num(&mut s, 3, false);
        let cond = binop(&mut s, BinOp::Lt, vi_c, three);
        // body: i = i + 1
        let vi_b = var(&mut s, iid);
        let one = num(&mut s, 1, false);
        let inc = binop(&mut s, BinOp::Add, vi_b, one);
        let vi_t = var(&mut s, iid);
        let assign = s.add_node(AstNode {
            tag: AstTag::Assign,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: vi_t.raw(),
            rhs: inc.raw(),
        });
        let w_extra = s.reserve_extra(2);
        s.set_extra(w_extra, 1); // bodyCount
        s.set_extra(ExtraIdx::new(w_extra.raw() + 1), assign.raw());
        let while_node = s.add_node(AstNode {
            tag: AstTag::WhileNode,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: cond.raw(),
            rhs: w_extra.raw(),
        });

        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        let mut counter = 0u32;
        let mut out = ComptimeValue::None;
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(
            ev.exec_stmt(
                vardecl,
                &mut scope,
                &mut counter,
                DEFAULT_ITER_CAP,
                &mut out,
                &mut ctx
            ),
            ExecResult::Continue
        );
        assert_eq!(
            ev.exec_stmt(
                while_node,
                &mut scope,
                &mut counter,
                DEFAULT_ITER_CAP,
                &mut out,
                &mut ctx
            ),
            ExecResult::Continue
        );
        assert_eq!(
            scope.lookup("i"),
            Some(&ComptimeValue::Int {
                bits: 3,
                width: 64,
                is_signed: false
            })
        );
        assert_eq!(counter, 3);
    }

    #[test]
    fn scope_bind_set_lookup_with_nesting() {
        let mut s = ComptimeScope::new();
        s.bind("x", ComptimeValue::Bool(true));
        assert_eq!(s.lookup("x"), Some(&ComptimeValue::Bool(true)));
        s.push();
        s.bind("y", ComptimeValue::Bool(false)); // inner local
        assert!(s.set("x", ComptimeValue::Bool(false))); // mutates outer
        assert_eq!(s.lookup("x"), Some(&ComptimeValue::Bool(false)));
        assert!(!s.set("z", ComptimeValue::Bool(true))); // unbound
        s.pop();
        assert!(s.lookup("y").is_none()); // inner local gone
    }

    #[test]
    fn as_i64_sign_extends_narrow_widths() {
        let v = ComptimeValue::Int {
            bits: 0xFF,
            width: 8,
            is_signed: true,
        };
        assert_eq!(v.as_i64(), -1);
        assert_eq!(v.as_u64(), 0xFF);
        let u = ComptimeValue::Int {
            bits: 0xFF,
            width: 8,
            is_signed: false,
        };
        assert_eq!(u.as_i64(), 0xFF);
    }

    #[test]
    fn at_call_os_predicate_uses_injected_host_os() {
        // @isLinux() folds to true under host_os = Linux, false under MacOs.
        let sp = StringPool::new();
        let id = sp.intern(b"isLinux").raw();
        let mut s = NodeStore::new();
        let at = s.add_node(AstNode {
            tag: AstTag::AtCall,
            op: 0,
            flags: 0, // bit0 clear = no-arg intrinsic
            main_token: 0,
            lhs: id,
            rhs: 0,
        });
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let scope = ComptimeScope::new();
        let mut linux = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(at, &scope, &mut linux), ComptimeValue::Bool(true));
        let mut mac = CompCtx::bare(Os::MacOs);
        assert_eq!(ev.eval(at, &scope, &mut mac), ComptimeValue::Bool(false));
    }
    fn unop(s: &mut NodeStore, op: UnaryOp, operand: NodeIdx) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::UnaryOp,
            op: op as u8,
            flags: 0,
            main_token: 0,
            lhs: operand.raw(),
            rhs: 0,
        })
    }
    fn strlit(s: &mut NodeStore, sid: u32) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::StringLit,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: sid,
            rhs: 0,
        })
    }
    fn index(s: &mut NodeStore, base: NodeIdx, idx: NodeIdx) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::Index,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: base.raw(),
            rhs: idx.raw(),
        })
    }
    fn assign(s: &mut NodeStore, target: NodeIdx, value: NodeIdx) -> NodeIdx {
        s.add_node(AstNode {
            tag: AstTag::Assign,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: target.raw(),
            rhs: value.raw(),
        })
    }

    #[test]
    fn bitwise_and_or_xor() {
        let mut s = NodeStore::new();
        let ops = [
            (BinOp::BitAnd, 0b1000u64),
            (BinOp::BitOr, 0b1110),
            (BinOp::BitXor, 0b0110),
        ];
        for (op, want) in ops {
            let (a, b) = (num(&mut s, 0b1100, false), num(&mut s, 0b1010, false));
            let n = binop(&mut s, op, a, b);
            assert_eq!(eval1(&s, n).as_u64(), want, "{op:?}");
        }
    }

    /// LHS=false never evaluates the RHS (a missing variable that would fold
    /// to None).
    #[test]
    fn logand_short_circuits_without_evaluating_rhs() {
        let sp = StringPool::new();
        let zid = sp.intern(b"z").raw();
        let mut s = NodeStore::new();
        let f = boollit(&mut s, false);
        let missing = var(&mut s, zid);
        let n = binop(&mut s, BinOp::LogAnd, f, missing);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let scope = ComptimeScope::new();
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(n, &scope, &mut ctx), ComptimeValue::Bool(false));
    }

    #[test]
    fn unary_negate_and_lognot() {
        let mut s = NodeStore::new();
        let five = num(&mut s, 5, false);
        let neg = unop(&mut s, UnaryOp::Neg, five);
        assert_eq!(eval1(&s, neg).as_i64(), -5);
        let t = boollit(&mut s, true);
        let ln = unop(&mut s, UnaryOp::LogNot, t);
        assert_eq!(eval1(&s, ln), ComptimeValue::Bool(false));
    }

    #[test]
    fn string_index_byte_and_out_of_bounds() {
        let sp = StringPool::new();
        let sid = sp.intern(b"abc").raw();
        let mut s = NodeStore::new();
        let base = strlit(&mut s, sid);
        let one = num(&mut s, 1, false);
        let ok = index(&mut s, base, one);
        let base2 = strlit(&mut s, sid);
        let big = num(&mut s, 99, false);
        let oob = index(&mut s, base2, big);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let scope = ComptimeScope::new();
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(ok, &scope, &mut ctx).as_u64(), b'b' as u64);
        assert!(ev.eval(oob, &scope, &mut ctx).is_none());
    }

    /// `type` values compare by TypeIdx.
    #[test]
    fn type_equality() {
        use jam_syntax::ast_flat::builtin;
        let sp = StringPool::new();
        let (tid, uid, vid) = (
            sp.intern(b"T").raw(),
            sp.intern(b"U").raw(),
            sp.intern(b"V").raw(),
        );
        let mut s = NodeStore::new();
        let (t1, u1) = (var(&mut s, tid), var(&mut s, uid));
        let eq_tu = binop(&mut s, BinOp::Eq, t1, u1);
        let (t2, v2) = (var(&mut s, tid), var(&mut s, vid));
        let eq_tv = binop(&mut s, BinOp::Eq, t2, v2);
        let (t3, v3) = (var(&mut s, tid), var(&mut s, vid));
        let ne_tv = binop(&mut s, BinOp::Ne, t3, v3);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        scope.bind("T", ComptimeValue::Type(builtin::I32));
        scope.bind("U", ComptimeValue::Type(builtin::I32));
        scope.bind("V", ComptimeValue::Type(builtin::F32));
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(eq_tu, &scope, &mut ctx), ComptimeValue::Bool(true));
        assert_eq!(ev.eval(eq_tv, &scope, &mut ctx), ComptimeValue::Bool(false));
        assert_eq!(ev.eval(ne_tv, &scope, &mut ctx), ComptimeValue::Bool(true));
    }

    #[test]
    fn aggregate_indexing() {
        let sp = StringPool::new();
        let tid = sp.intern(b"t").raw();
        let mut s = NodeStore::new();
        let base = var(&mut s, tid);
        let one = num(&mut s, 1, false);
        let n = index(&mut s, base, one);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        let mk = |v: u64| ComptimeValue::Int {
            bits: v,
            width: 32,
            is_signed: true,
        };
        scope.bind("t", ComptimeValue::Aggregate(vec![mk(10), mk(20), mk(30)]));
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(n, &scope, &mut ctx).as_u64(), 20);
    }

    #[test]
    fn eval_required_diagnostics() {
        let sp = StringPool::new();
        let mid = sp.intern(b"missing").raw();
        let mut s = NodeStore::new();
        let miss = var(&mut s, mid);
        let n42 = num(&mut s, 42, false);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let scope = ComptimeScope::new();

        let mut diags = Diagnostics::new();
        let mut ctx = CompCtx {
            resolver: None,
            emitter: None,
            diags: Some(&mut diags),
            loc: SrcLoc::new("test.jam", 1),
            host_os: Os::Linux,
        };
        assert!(ev.eval_required(miss, &scope, &mut ctx).is_none());
        drop(ctx);
        assert!(diags.has_errors());
        assert_eq!(diags.error_count(), 1);

        let mut diags2 = Diagnostics::new();
        let mut ctx2 = CompCtx {
            resolver: None,
            emitter: None,
            diags: Some(&mut diags2),
            loc: SrcLoc::new("test.jam", 1),
            host_os: Os::Linux,
        };
        assert!(ev.eval_required(n42, &scope, &mut ctx2).is_int());
        drop(ctx2);
        assert!(!diags2.has_errors());
    }

    #[test]
    fn exec_assign_to_undeclared_errors() {
        let sp = StringPool::new();
        let nid = sp.intern(b"neverDeclared").raw();
        let mut s = NodeStore::new();
        let tgt = var(&mut s, nid);
        let one = num(&mut s, 1, false);
        let asn = assign(&mut s, tgt, one);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        let mut diags = Diagnostics::new();
        let mut ctx = CompCtx {
            resolver: None,
            emitter: None,
            diags: Some(&mut diags),
            loc: SrcLoc::new("test.jam", 1),
            host_os: Os::Linux,
        };
        let mut iter = 0u32;
        let mut ret = ComptimeValue::None;
        let r = ev.exec_stmt(asn, &mut scope, &mut iter, 1000, &mut ret, &mut ctx);
        assert!(matches!(r, ExecResult::Error));
        drop(ctx);
        assert!(diags.has_errors());
    }

    /// The cap trips BEFORE the 101st body run, leaving i == 100, and pushes
    /// a diagnostic.
    #[test]
    fn exec_while_iteration_cap_trips() {
        let sp = StringPool::new();
        let iid = sp.intern(b"i").raw();
        let mut s = NodeStore::new();
        let vi_b = var(&mut s, iid);
        let one = num(&mut s, 1, false);
        let inc = binop(&mut s, BinOp::Add, vi_b, one);
        let vi_t = var(&mut s, iid);
        let asn = assign(&mut s, vi_t, inc);
        let w_extra = s.reserve_extra(2);
        s.set_extra(w_extra, 1);
        s.set_extra(ExtraIdx::new(w_extra.raw() + 1), asn.raw());
        let t = boollit(&mut s, true);
        let w = s.add_node(AstNode {
            tag: AstTag::WhileNode,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: t.raw(),
            rhs: w_extra.raw(),
        });
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        scope.bind(
            "i",
            ComptimeValue::Int {
                bits: 0,
                width: 64,
                is_signed: false,
            },
        );
        let mut diags = Diagnostics::new();
        let mut ctx = CompCtx {
            resolver: None,
            emitter: None,
            diags: Some(&mut diags),
            loc: SrcLoc::new("test.jam", 1),
            host_os: Os::Linux,
        };
        let mut iter = 0u32;
        let mut ret = ComptimeValue::None;
        let r = ev.exec_stmt(w, &mut scope, &mut iter, 100, &mut ret, &mut ctx);
        assert!(matches!(r, ExecResult::IterationCap));
        drop(ctx);
        assert!(diags.has_errors());
        assert_eq!(scope.lookup("i").unwrap().as_u64(), 100);
    }

    /// A failing statement stops the block before later statements run.
    #[test]
    fn exec_block_short_circuits_on_error() {
        let sp = StringPool::new();
        let xid = sp.intern(b"x").raw();
        let yid = sp.intern(b"y").raw();
        let mut s = NodeStore::new();
        // var x = 0
        let zero = num(&mut s, 0, false);
        let vd_extra = s.reserve_extra(3);
        s.set_extra(vd_extra, xid);
        s.set_extra(ExtraIdx::new(vd_extra.raw() + 1), 0);
        s.set_extra(ExtraIdx::new(vd_extra.raw() + 2), zero.raw());
        let vardecl = s.add_node(AstNode {
            tag: AstTag::VarDecl,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: vd_extra.raw(),
            rhs: 0,
        });
        // y = 1 (y never declared -> Error)
        let ty = var(&mut s, yid);
        let one = num(&mut s, 1, false);
        let bad = assign(&mut s, ty, one);
        // x = 99 (must never run)
        let tx = var(&mut s, xid);
        let n99 = num(&mut s, 99, false);
        let good = assign(&mut s, tx, n99);
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        let mut ctx = CompCtx::bare(Os::Linux);
        let mut iter = 0u32;
        let mut ret = ComptimeValue::None;
        let r = ev.exec_block(
            &[vardecl, bad, good],
            &mut scope,
            &mut iter,
            1000,
            &mut ret,
            &mut ctx,
        );
        assert!(matches!(r, ExecResult::Error));
        assert_eq!(scope.lookup("x").unwrap().as_u64(), 0);
    }

    #[test]
    fn member_access_str_length() {
        let sp = StringPool::new();
        let sid = sp.intern(b"s").raw();
        let hello = sp.intern(b"hello").raw();
        let mut s = NodeStore::new();
        let base = var(&mut s, sid);
        let access = s.add_node(AstNode {
            tag: AstTag::MemberAccess,
            op: 0,
            flags: 0,
            main_token: 0,
            lhs: base.raw(),
            rhs: sp.intern(b"length").raw(),
        });
        let tp = TypePool::new();
        let ev = ComptimeEvaluator::new(&s, &sp, &tp);
        let mut scope = ComptimeScope::new();
        scope.bind("s", ComptimeValue::Str(StringIdx::new(hello)));
        let mut ctx = CompCtx::bare(Os::Linux);
        assert_eq!(ev.eval(access, &scope, &mut ctx).as_u64(), 5);
    }
}
