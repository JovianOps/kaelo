//! Lowering a kaelo `Chunk` to Cranelift IR.
//!
//! Scope: integer-only functions — parameters, locals, arithmetic,
//! comparisons, `if`/`while` control flow, `return`, and direct calls to
//! functions that are already compiled. Anything else (globals, natives,
//! strings, arrays, structs, floats) makes `compile` return None and the
//! caller falls back to the interpreter.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{AbiParam, Block, Function, InstBuilder, MemFlagsData, Signature, UserFuncName};
use cranelift_codegen::isa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use std::collections::HashSet;
use std::sync::Arc;

use crate::vm::{Chunk, Op, Value};

pub struct JitCode {
    pub ptr: *const u8,
    pub len: usize,
}

impl JitCode {
    /// Call with `n` i64 arguments; `fns` is the call table (one slot per
    /// global id). Arguments go in registers, not through an argv array.
    pub unsafe fn call(&self, args: &[i64], fns: *const *const u8) -> i64 {
        match args.len() {
        0 => {
            let f: extern "C" fn(i64, *const *const u8) -> i64 = std::mem::transmute(self.ptr);
            f(0, fns)
        }
        1 => {
            let f: extern "C" fn(i64, *const *const u8, i64) -> i64 = std::mem::transmute(self.ptr);
            f(1, fns, args[0])
        }
        2 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(2, fns, args[0], args[1])
        }
        3 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(3, fns, args[0], args[1], args[2])
        }
        4 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(4, fns, args[0], args[1], args[2], args[3])
        }
        5 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64, i64, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(5, fns, args[0], args[1], args[2], args[3], args[4])
        }
        6 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64, i64, i64, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(6, fns, args[0], args[1], args[2], args[3], args[4], args[5])
        }
        7 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64, i64, i64, i64, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(7, fns, args[0], args[1], args[2], args[3], args[4], args[5], args[6])
        }
        8 => {
            let f: extern "C" fn(i64, *const *const u8, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 = std::mem::transmute(self.ptr);
            f(8, fns, args[0], args[1], args[2], args[3], args[4], args[5], args[6], args[7])
        }
            _ => 0,
        }
    }
}

/// Copy machine code into fresh executable memory and return its address.
/// The memory is never freed: compiled functions live as long as the process.
pub fn install(code: &[u8]) -> *const u8 {
    let mem = os::alloc_writable(code.len());
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), mem, code.len());
        os::make_executable(mem, code.len());
    }
    mem
}

#[cfg(windows)]
mod os {
    extern "system" {
        fn VirtualAlloc(addr: *const u8, size: usize, ty: u32, protect: u32) -> *mut u8;
        fn VirtualProtect(addr: *const u8, size: usize, protect: u32, old: *mut u32) -> i32;
        fn GetCurrentProcess() -> *mut u8;
        fn FlushInstructionCache(process: *mut u8, addr: *const u8, size: usize) -> i32;
    }
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;

    pub fn alloc_writable(len: usize) -> *mut u8 {
        let p = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        assert!(!p.is_null(), "VirtualAlloc failed");
        p
    }

    pub unsafe fn make_executable(p: *mut u8, len: usize) {
        let mut old = 0u32;
        assert!(VirtualProtect(p, len, PAGE_EXECUTE_READ, &mut old) != 0, "VirtualProtect failed");
        FlushInstructionCache(GetCurrentProcess(), p, len);
    }
}

#[cfg(unix)]
mod os {
    extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    }
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const PROT_EXEC: i32 = 4;
    const MAP_PRIVATE: i32 = 0x02;
    #[cfg(target_os = "linux")]
    const MAP_ANON: i32 = 0x20;
    #[cfg(not(target_os = "linux"))]
    const MAP_ANON: i32 = 0x1000; // macOS and the BSDs

    pub fn alloc_writable(len: usize) -> *mut u8 {
        let p = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0) };
        assert!(p as isize != -1, "mmap failed");
        p
    }

    pub unsafe fn make_executable(p: *mut u8, len: usize) {
        // W^X: write first, then flip to read+exec (arm64 macOS forbids RWX)
        assert!(mprotect(p, len, PROT_READ | PROT_EXEC) == 0, "mprotect failed");
        flush_icache(p, len);
    }

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    unsafe fn flush_icache(p: *mut u8, len: usize) {
        extern "C" {
            fn sys_icache_invalidate(start: *mut u8, len: usize);
        }
        sys_icache_invalidate(p, len);
    }

    #[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
    unsafe fn flush_icache(p: *mut u8, len: usize) {
        extern "C" {
            fn __clear_cache(start: *mut u8, end: *mut u8);
        }
        __clear_cache(p, p.add(len));
    }

    #[cfg(not(target_arch = "aarch64"))]
    unsafe fn flush_icache(_p: *mut u8, _len: usize) {} // x86 keeps caches coherent
}

pub fn isa() -> Option<Arc<dyn isa::TargetIsa>> {
    let mut flag_builder = settings::builder();
    flag_builder.set("is_pic", "false").ok()?;
    isa::lookup(target_lexicon::Triple::host())
        .ok()?
        .finish(settings::Flags::new(flag_builder))
        .ok()
}

type V = cranelift_codegen::ir::Value;

/// Compile `chunk` as `fn(argc: i64, argv: *const i64) -> i64`.
/// Returns None when the chunk uses anything this backend does not support.
/// `callable` maps the global id of every function this code may call to its
/// arity: only functions whose native code is already in the call table (or
/// the function being compiled), so a table slot is never null when called.
pub fn compile(
    chunk: &Chunk,
    n_params: usize,
    callable: &std::collections::HashMap<u32, usize>,
) -> Option<JitCode> {
    for c in &chunk.consts {
        match c {
            Value::Int(_) => {}
            _ => return None, // strings, arrays and floats are not lowered yet
        }
    }

    let isa = isa()?;
    let mut ctx = Context::new();
    let mut sig = Signature::new(isa.default_call_conv());
    sig.params.push(AbiParam::new(types::I64)); // argc
    sig.params.push(AbiParam::new(types::I64)); // call table: *const *const u8
    for _ in 0..n_params {
        sig.params.push(AbiParam::new(types::I64));
    }
    sig.returns.push(AbiParam::new(types::I64));
    ctx.func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

    let code = &chunk.code;
    let n_locals = chunk.n_locals as usize;

    // every jump target gets its own block
    let mut targets: HashSet<usize> = HashSet::new();
    for (i, op) in code.iter().enumerate() {
        let off = match op {
            Op::Jump(o) | Op::JumpIfFalse(o) | Op::Loop(o) => *o,
            _ => continue,
        };
        let t = i as i64 + 1 + off as i64;
        if t < 0 || t as usize > code.len() {
            return None;
        }
        targets.insert(t as usize);
    }

    let mut fn_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);

    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    let table_v = builder.block_params(entry)[1];

    let vars: Vec<Variable> = (0..n_locals).map(|_| builder.declare_var(types::I64)).collect();

    // one Cranelift block per kaelo instruction: trivially correct, and the
    // cost is one well-predicted jump per instruction
    let blocks: Vec<Block> = (0..code.len()).map(|_| builder.create_block()).collect();
    let done = builder.create_block();

    // entry block loads the parameters and jumps into the first instruction
    builder.switch_to_block(entry);
    for slot in 0..n_locals {
        let v = if slot < n_params {
            builder.block_params(entry)[2 + slot]
        } else {
            builder.ins().iconst(types::I64, 0)
        };
        builder.def_var(vars[slot], v);
    }
    match blocks.first() {
        Some(first) => {
            builder.ins().jump(*first, &[]);
        }
        None => {
            builder.ins().jump(done, &[]);
        }
    }

    let mut st: Vec<V> = Vec::new();
    let mut result: Option<V> = None;
    let mut sig_cache: Vec<Option<cranelift_codegen::ir::SigRef>> = Vec::new();

    for (ip, op) in code.iter().enumerate() {
        builder.switch_to_block(blocks[ip]);
        let mut terminated = false;

        macro_rules! pop {
            () => {
                st.pop()
            };
        }

        match op {
            Op::Const(i) => match &chunk.consts[*i as usize] {
                Value::Int(n) => st.push(builder.ins().iconst(types::I64, *n)),
                _ => return None,
            },
            Op::Pop => {
                pop!();
            }
            Op::True => st.push(builder.ins().iconst(types::I64, 1)),
            Op::False | Op::None => st.push(builder.ins().iconst(types::I64, 0)),
            Op::LoadLocal(s) => {
                let v = builder.use_var(vars[*s as usize]);
                st.push(v);
            }
            Op::StoreLocal(s) => {
                let v = match pop!() {
                    Some(v) => v,
                    None => return None,
                };
                builder.def_var(vars[*s as usize], v);
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Eq | Op::Ne | Op::Lt | Op::Le
            | Op::Gt | Op::Ge => {
                let b = match pop!() {
                    Some(v) => v,
                    None => return None,
                };
                let a = match pop!() {
                    Some(v) => v,
                    None => return None,
                };
                let v = match op {
                    Op::Add => builder.ins().iadd(a, b),
                    Op::Sub => builder.ins().isub(a, b),
                    Op::Mul => builder.ins().imul(a, b),
                    Op::Div => {
                        // checked: interpreter rejects div-by-zero and MIN/-1
                        let is_zero = builder.ins().icmp_imm_s(IntCC::Equal, b, 0);
                        let trap = builder.create_block();
                        let ok = builder.create_block();
                        builder.ins().brif(is_zero, trap, &[], ok, &[]);
                        builder.switch_to_block(trap);
                        builder.ins().trap(cranelift_codegen::ir::TrapCode::INTEGER_OVERFLOW);
                        builder.switch_to_block(ok);
                        builder.seal_block(trap);
                        builder.seal_block(ok);
                        builder.ins().sdiv(a, b)
                    }
                    Op::Mod => {
                        let is_zero = builder.ins().icmp_imm_s(IntCC::Equal, b, 0);
                        let trap = builder.create_block();
                        let ok = builder.create_block();
                        builder.ins().brif(is_zero, trap, &[], ok, &[]);
                        builder.switch_to_block(trap);
                        builder.ins().trap(cranelift_codegen::ir::TrapCode::INTEGER_OVERFLOW);
                        builder.switch_to_block(ok);
                        builder.seal_block(trap);
                        builder.seal_block(ok);
                        builder.ins().srem(a, b)
                    }
                    Op::Eq => builder.ins().icmp(IntCC::Equal, a, b),
                    Op::Ne => builder.ins().icmp(IntCC::NotEqual, a, b),
                    Op::Lt => builder.ins().icmp(IntCC::SignedLessThan, a, b),
                    Op::Le => builder.ins().icmp(IntCC::SignedLessThanOrEqual, a, b),
                    Op::Gt => builder.ins().icmp(IntCC::SignedGreaterThan, a, b),
                    Op::Ge => builder.ins().icmp(IntCC::SignedGreaterThanOrEqual, a, b),
                    _ => return None,
                };
                st.push(v);
            }
            Op::CallGlobal(gid, argc) => {
                let gid = *gid;
                let argc = *argc as usize;
                if callable.get(&gid) != Some(&argc) {
                    return None; // not compiled yet, a native, or wrong arity
                }
                let mut argv_vals: Vec<V> = Vec::with_capacity(argc);
                for _ in 0..argc {
                    argv_vals.push(st.pop()?);
                }
                argv_vals.reverse();
                let idx = gid as i64;
                let addr = builder.ins().iadd_imm_s(table_v, idx * 8);
                let fp = builder.ins().load(types::I64, MemFlagsData::new(), addr, 0);
                if sig_cache.len() <= argc {
                    sig_cache.resize(argc + 1, None);
                }
                let callee_sig = match sig_cache[argc] {
                    Some(s) => s,
                    None => {
                        let mut cs = Signature::new(isa.default_call_conv());
                        cs.params.push(AbiParam::new(types::I64));
                        cs.params.push(AbiParam::new(types::I64));
                        for _ in 0..argc {
                            cs.params.push(AbiParam::new(types::I64));
                        }
                        cs.returns.push(AbiParam::new(types::I64));
                        let r = builder.import_signature(cs);
                        sig_cache[argc] = Some(r);
                        r
                    }
                };
                let argc_v = builder.ins().iconst(types::I64, argc as i64);
                let mut args: Vec<V> = vec![argc_v, table_v];
                args.extend(argv_vals);
                let call = builder.ins().call_indirect(callee_sig, fp, &args);
                st.push(builder.inst_results(call)[0]);
            }
            Op::Jump(off) => {
                if !st.is_empty() {
                    return None; // a value live across a control edge is not SSA
                }
                let t = (ip as i64 + 1 + *off as i64) as usize;
                let target = *blocks.get(t)?;
                builder.ins().jump(target, &[]);
                terminated = true;
            }
            Op::JumpIfFalse(off) => {
                let a = match pop!() {
                    Some(v) => v,
                    None => return None,
                };
                if !st.is_empty() {
                    return None; // live value across the branch
                }
                let t = (ip as i64 + 1 + *off as i64) as usize;
                let target = *blocks.get(t)?;
                let fall = *blocks.get(ip + 1).unwrap_or(&done);
                // brif takes the TRUE branch first: the condition was "jump to
                // target when false", so the fallthrough is the true side
                builder.ins().brif(a, fall, &[], target, &[]);
                terminated = true;
            }
            Op::Loop(off) => {
                if !st.is_empty() {
                    return None;
                }
                let t = (ip as i64 + 1 + *off as i64) as usize;
                let target = *blocks.get(t)?;
                builder.ins().jump(target, &[]);
                terminated = true;
            }
            Op::Return => {
                let v = st.pop().unwrap_or_else(|| builder.ins().iconst(types::I64, 0));
                builder.ins().return_(&[v]);
                terminated = true;
                result = None;
            }
            _ => return None,
        }

        if !terminated {
            match blocks.get(ip + 1) {
                Some(next) => {
                    builder.ins().jump(*next, &[]);
                }
                None => {
                    builder.ins().jump(done, &[]);
                }
            }
        }
    }

    // completion value: top of the stack at the end, or 0
    builder.switch_to_block(done);
    let ret = result
        .or_else(|| st.last().copied())
        .unwrap_or_else(|| builder.ins().iconst(types::I64, 0));
    builder.ins().return_(&[ret]);

    builder.seal_all_blocks();
    builder.finalize(isa.frontend_config());

    let mut ctrl = ControlPlane::default();
    let compiled = match ctx.compile(&*isa, &mut ctrl) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("jit compile error: {:?}", e.inner);
            return None;
        }
    };
    let buf = compiled.code_buffer();
    if buf.is_empty() {
        return None;
    }
    Some(JitCode { ptr: install(buf), len: buf.len() })
}