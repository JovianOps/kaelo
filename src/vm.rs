use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::rc::Rc;

#[derive(Debug)]
pub struct RtError {
    pub msg: String,
}

impl RtError {
    pub fn new(msg: impl Into<String>) -> Self {
        RtError { msg: msg.into() }
    }
}

impl fmt::Display for RtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.msg)
    }
}

pub type R<T> = Result<T, RtError>;

pub struct ArrayVal {
    pub items: RefCell<Vec<Value>>,
    pub frozen: bool,
}

pub struct FuncObj {
    pub name: Rc<str>,
    pub chunk: Rc<Chunk>,
    pub n_params: u32,
    /// per-function JIT slot: None = not tried, Some(None) = not compilable
    pub jit: RefCell<Option<Option<Rc<crate::jit::JitCode>>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Len,
    Push,
    Pop,
}

pub struct NativeFn(pub Box<dyn Fn(&mut Vm, &[Value]) -> R<Value>>, pub Option<Builtin>);

#[derive(Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(Rc<String>),
    Array(Rc<ArrayVal>),
    Struct(Rc<RefCell<HashMap<String, Value>>>),
    Func(Rc<FuncObj>),
    Native(Rc<NativeFn>),
    None,
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Bool(_) => "bool",
            Value::Str(_) => "string",
            Value::Array(_) => "array",
            Value::Struct(_) => "struct",
            Value::Func(_) => "function",
            Value::Native(_) => "function",
            Value::None => "none",
        }
    }

    pub fn truthy(&self) -> R<bool> {
        match self {
            Value::Bool(b) => Ok(*b),
            other => Err(RtError::new(format!(
                "expected bool in condition, got {}",
                other.type_name()
            ))),
        }
    }

    pub fn render(&self) -> String {
        match self {
            Value::Str(s) => s.to_string(),
            Value::None => "none".to_string(),
            Value::Array(a) => {
                let items: Vec<String> = a.items.borrow().iter().map(|v| v.render()).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Struct(m) => {
                let m = m.borrow();
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                let items: Vec<String> = keys.iter().map(|k| format!("{}: {}", k, m[*k].render())).collect();
                format!("{{{}}}", items.join(", "))
            }
            other => format!("{:?}", other),
        }
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(i) => write!(f, "{}", i),
            Value::Float(x) => write!(f, "{}", x),
            Value::Bool(b) => write!(f, "{}", b),
            Value::Str(s) => write!(f, "{:?}", s),
            Value::Array(a) => write!(f, "array(len {})", a.items.borrow().len()),
            Value::Struct(_) => write!(f, "struct"),
            Value::Func(fun) => write!(f, "<fn {}>", fun.name),
            Value::Native(_) => write!(f, "<native>"),
            Value::None => write!(f, "none"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Op {
    Const(u32),
    Pop,
    True,
    False,
    None,
    LoadLocal(u32),
    StoreLocal(u32),
    LoadGlobal(u32),
    StoreGlobal(u32),
    StoreGlobalConst(u32),
    DefGlobal(u32),
    AppendLocal(u32),
    AppendGlobal(u32),
    // fused for-loop step: length check + element fetch + store in one op
    IterNext(u32, u32, u32, i32),
    IncrLocal(u32),
    /// call a named global (natives, functions, values)
    CallGlobal(u32, u32),
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Neg,
    Not,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Jump(i32),
    JumpIfFalse(i32),
    Loop(i32),
    Call(u32),
    Return,
    Array(u32, bool),
    Struct(u32, u32),
    Field(u32),
    FieldSet(u32),
    Index,
    IndexSet,
    Len,
    Dup,
}

pub struct Chunk {
    pub code: Vec<Op>,
    pub consts: Vec<Value>,
    pub names: Vec<Rc<str>>,
    pub n_locals: u32,
    pub n_params: u32,
}

struct Pc {
    fi: usize,
    chunk: Rc<Chunk>,
    ip: usize,
    base: usize,
}

pub struct Frame {
    pub chunk: Rc<Chunk>,
    pub ip: usize,
    pub base: usize,
}

/// Drop a value, skipping the out-of-line drop glue for the variants that
/// own nothing. The hot loop pops and overwrites mostly ints and bools.
#[inline(always)]
fn discard(v: Value) {
    match v {
        Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::None => std::mem::forget(v),
        other => drop(other),
    }
}

trait TruncateTrivial {
    fn truncate_trivial(&mut self, len: usize);
}

impl TruncateTrivial for Vec<Value> {
    /// Shrink the stack when the caller has checked that every removed slot
    /// holds a variant with no heap data, so there is nothing to drop.
    #[inline(always)]
    fn truncate_trivial(&mut self, len: usize) {
        debug_assert!(self[len..].iter().all(|v| matches!(v, Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::None)));
        if len <= self.len() {
            // SAFETY: shrinking only, and the dropped slots own no heap data
            unsafe { self.set_len(len) }
        }
    }
}

#[inline(always)]
fn int_binop(op: Op, x: i64, y: i64) -> R<Value> {
    let overflow = || RtError::new("integer overflow (checked arithmetic is on)");
    let v = match op {
        Op::Add => x.checked_add(y).ok_or_else(overflow)?,
        Op::Sub => x.checked_sub(y).ok_or_else(overflow)?,
        Op::Mul => x.checked_mul(y).ok_or_else(overflow)?,
        Op::Div => {
            if y == 0 {
                return Err(RtError::new("division by zero"));
            }
            x.checked_div(y).ok_or_else(overflow)?
        }
        Op::Mod => {
            if y == 0 {
                return Err(RtError::new("modulo by zero"));
            }
            x.checked_rem(y).ok_or_else(overflow)?
        }
        Op::Eq => return Ok(Value::Bool(x == y)),
        Op::Ne => return Ok(Value::Bool(x != y)),
        Op::Lt => return Ok(Value::Bool(x < y)),
        Op::Le => return Ok(Value::Bool(x <= y)),
        Op::Gt => return Ok(Value::Bool(x > y)),
        Op::Ge => return Ok(Value::Bool(x >= y)),
        _ => return Err(RtError::new("bad opcode")),
    };
    Ok(Value::Int(v))
}

/// Append rhs into slot, growing the buffer in place when we hold the only
/// reference. This is what makes `s += "ab"` in a loop linear instead of O(n^2).
fn append_into(slot: &mut Value, rhs: &Value) -> R<()> {
    match (slot, rhs) {
        (Value::Str(buf), Value::Str(other)) => {
            if let Some(b) = Rc::get_mut(buf) {
                b.push_str(other);
            } else {
                *buf = Rc::new(format!("{}{}", buf, other));
            }
            Ok(())
        }
        (Value::Int(a), Value::Int(b)) => match a.checked_add(*b) {
            Some(v) => {
                *a = v;
                Ok(())
            }
            None => Err(RtError::new("integer overflow (checked arithmetic is on)")),
        },
        (Value::Float(a), Value::Float(b)) => {
            *a += *b;
            Ok(())
        }
        (Value::Str(_), other) => Err(RtError::new(format!(
            "cannot append {} to string",
            other.type_name()
        ))),
        (other, _) => Err(RtError::new(format!(
            "cannot append to {}",
            other.type_name()
        ))),
    }
}

pub struct Vm {
    pub globals: Vec<Value>,
    global_kind: Vec<u8>, // 0 = undeclared, 1 = let, 2 = var
    global_ids: HashMap<String, u32>,
    global_names: Vec<Rc<str>>,
    frames: Vec<Frame>,
    stack: Vec<Value>,
    pub out: Rc<RefCell<dyn Write>>,
    pub steps: u64,
    rng: u64,
    pub structs: HashMap<String, Vec<String>>,
    main: Option<Rc<Chunk>>,
    /// scratch for native calls, reused so a hot loop of push()/len() does not
    /// allocate a Vec per call
    args_buf: Vec<Value>,
    /// call table for JIT'd code: one `*const u8` per global id
    pub jit_table: Vec<*const u8>,
    /// Opt-in. When false every program runs in the interpreter, which
    /// implements every guarantee (checked arithmetic, step limit, clear errors).
    /// The JIT is an accelerator for numeric code and does not cover those.
    pub jit_enabled: bool,
}

const MAX_STEPS: u64 = 200_000_000;

impl Vm {
    pub fn new() -> Self {
        let mut vm = Vm {
            globals: Vec::new(),
            global_kind: Vec::new(),
            global_ids: HashMap::new(),
            global_names: Vec::new(),
            frames: Vec::new(),
            stack: Vec::new(),
            out: Rc::new(RefCell::new(std::io::stdout())),
            steps: 0,
            rng: 0x2545F4914F6CDD1D,
            structs: HashMap::new(),
            main: None,
            args_buf: Vec::with_capacity(8),
            jit_table: Vec::new(),
            jit_enabled: false,
        };
        vm.install_builtins();
        vm
    }

    pub fn define_global(&mut self, name: &str, v: Value) -> u32 {
        let id = self.global_id(name) as usize;
        self.ensure_global(id);
        self.globals[id] = v;
        self.global_kind[id] = 2;
        id as u32
    }

    fn ensure_global(&mut self, id: usize) {
        if id >= self.globals.len() {
            self.globals.resize(id + 1, Value::None);
            self.global_kind.resize(id + 1, 0);
        }
    }

    fn global_id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.global_ids.get(name) {
            return *id;
        }
        let id = self.global_names.len() as u32;
        self.global_names.push(Rc::from(name));
        self.global_ids.insert(name.to_string(), id);
        id
    }

    pub fn set_seed(&mut self, seed: i64) {
        self.rng = (seed as u64) | 1;
    }

    /// global ids that hold a function
    /// Functions JIT code for `f` may call directly: those already compiled,
    /// plus `f` itself (recursion), each with its arity.
    fn jit_callable(&self, f: &Rc<FuncObj>) -> HashMap<u32, usize> {
        let mut out = HashMap::new();
        for (i, v) in self.globals.iter().enumerate() {
            if let Value::Func(g) = v {
                if Rc::ptr_eq(g, f) || matches!(&*g.jit.borrow(), Some(Some(_))) {
                    out.insert(i as u32, g.n_params as usize);
                }
            }
        }
        out
    }
    pub fn rebuild_jit_table(&mut self) {
        self.jit_table.clear();
        self.jit_table.resize(self.globals.len(), std::ptr::null());
        for (i, v) in self.globals.iter().enumerate() {
            if let Value::Func(f) = v {
                if let Some(c) = f.jit.borrow().clone().flatten() {
                    self.jit_table[i] = c.ptr;
                }
            }
        }
    }

    pub fn set_main(&mut self, chunk: Rc<Chunk>) {
        self.main = Some(chunk);
    }

    /// Bind the compiler's name ids to this VM's global ids (builtins are
    /// already registered, so ids have to be remapped before the chunk runs).
    pub fn link(&mut self, chunk: &mut Chunk) {
        let remap = self.remap_for(&chunk.names);
        for op in chunk.code.iter_mut() {
            match op {
                Op::LoadGlobal(id) | Op::StoreGlobal(id) | Op::StoreGlobalConst(id) | Op::DefGlobal(id) | Op::AppendGlobal(id) | Op::CallGlobal(id, _) => {
                    *id = remap[*id as usize];
                }
                _ => {}
            }
        }
    }

    fn remap_for(&mut self, names: &[Rc<str>]) -> Vec<u32> {
        let mut remap = Vec::with_capacity(names.len());
        for n in names {
            let id = match self.global_ids.get(n.as_ref()) {
                Some(id) => *id,
                None => {
                    let id = self.global_names.len() as u32;
                    self.global_names.push(n.clone());
                    self.global_ids.insert(n.to_string(), id);
                    self.ensure_global(id as usize);
                    id
                }
            };
            remap.push(id);
        }
        remap
    }

    pub fn main_chunk(&self) -> Option<Rc<Chunk>> {
        self.main.clone()
    }

    fn next_rand(&mut self) -> f64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let v = x.wrapping_mul(0x2545F4914F6CDD1D);
        (v >> 11) as f64 / (1u64 << 53) as f64
    }

    fn install_builtins(&mut self) {
        macro_rules! def {
            ($name:expr, $tag:expr, $f:expr) => {{
                let f: Box<dyn Fn(&mut Vm, &[Value]) -> R<Value>> = Box::new($f);
                self.define_global($name, Value::Native(Rc::new(NativeFn(f, $tag))));
            }};
        }

        def!("print", None, |vm, args| {
            let parts: Vec<String> = args.iter().map(|v| v.render()).collect();
            let _ = writeln!(vm.out.borrow_mut(), "{}", parts.join(" "));
            Ok(Value::None)
        });

        def!("len", Some(Builtin::Len), |_, args| match args.first() {
            Some(Value::Str(s)) => Ok(Value::Int(s.len() as i64)),
            Some(Value::Array(a)) => Ok(Value::Int(a.items.borrow().len() as i64)),
            Some(other) => Err(RtError::new(format!("len() needs string or array, got {}", other.type_name()))),
            None => Err(RtError::new("len() needs 1 argument")),
        });

        def!("push", Some(Builtin::Push), |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Array(a)), Some(v)) => {
                if a.frozen {
                    return Err(RtError::new("cannot mutate an immutable array (declared with let)"));
                }
                a.items.borrow_mut().push(v.clone());
                Ok(Value::None)
            }
            (Some(other), _) => Err(RtError::new(format!("push() needs array, got {}", other.type_name()))),
            _ => Err(RtError::new("push() needs 2 arguments")),
        });

        def!("pop", Some(Builtin::Pop), |_, args| match args.first() {
            Some(Value::Array(a)) => {
                if a.frozen {
                    return Err(RtError::new("cannot mutate an immutable array (declared with let)"));
                }
                Ok(a.items.borrow_mut().pop().unwrap_or(Value::None))
            }
            Some(other) => Err(RtError::new(format!("pop() needs array, got {}", other.type_name()))),
            None => Err(RtError::new("pop() needs 1 argument")),
        });

        def!("str", None, |_, args| match args.first() {
            Some(v) => Ok(Value::Str(Rc::new(v.render()))),
            None => Err(RtError::new("str() needs 1 argument")),
        });

        def!("int", None, |_, args| match args.first() {
            Some(Value::Int(i)) => Ok(Value::Int(*i)),
            Some(Value::Float(f)) => Ok(Value::Int(*f as i64)),
            Some(Value::Str(s)) => s.trim().parse::<i64>().map(Value::Int).map_err(|_| {
                RtError::new(format!("int() cannot parse {:?}", s))
            }),
            Some(other) => Err(RtError::new(format!("int() needs number or string, got {}", other.type_name()))),
            None => Err(RtError::new("int() needs 1 argument")),
        });

        def!("float", None, |_, args| match args.first() {
            Some(Value::Float(f)) => Ok(Value::Float(*f)),
            Some(Value::Int(i)) => Ok(Value::Float(*i as f64)),
            Some(Value::Str(s)) => s.trim().parse::<f64>().map(Value::Float).map_err(|_| {
                RtError::new(format!("float() cannot parse {:?}", s))
            }),
            Some(other) => Err(RtError::new(format!("float() needs number or string, got {}", other.type_name()))),
            None => Err(RtError::new("float() needs 1 argument")),
        });

        macro_rules! math1 {
            ($name:expr, $f:expr) => {
                def!($name, None, move |_, args| match args.first() {
                    Some(Value::Int(i)) => Ok(Value::Float($f(*i as f64))),
                    Some(Value::Float(x)) => Ok(Value::Float($f(*x))),
                    Some(other) => Err(RtError::new(format!("{}() needs number, got {}", $name, other.type_name()))),
                    None => Err(RtError::new(format!("{}() needs 1 argument", $name))),
                });
            };
        }

        math1!("sqrt", |x: f64| x.sqrt());
        math1!("sin", |x: f64| x.sin());
        math1!("cos", |x: f64| x.cos());
        math1!("abs", |x: f64| x.abs());
        math1!("floor", |x: f64| x.floor());
        math1!("ceil", |x: f64| x.ceil());

        def!("round", None, |_, args| match args.first() {
            Some(Value::Float(x)) => Ok(Value::Int(x.round() as i64)),
            Some(Value::Int(i)) => Ok(Value::Int(*i)),
            Some(other) => Err(RtError::new(format!("round() needs number, got {}", other.type_name()))),
            None => Err(RtError::new("round() needs 1 argument")),
        });

        def!("min", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Int(a)), Some(Value::Int(b))) => Ok(Value::Int((*a).min(*b))),
            (Some(Value::Float(a)), Some(Value::Float(b))) => Ok(Value::Float(a.min(*b))),
            _ => Err(RtError::new("min() needs two numbers")),
        });

        def!("max", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Int(a)), Some(Value::Int(b))) => Ok(Value::Int((*a).max(*b))),
            (Some(Value::Float(a)), Some(Value::Float(b))) => Ok(Value::Float(a.max(*b))),
            _ => Err(RtError::new("max() needs two numbers")),
        });

        def!("rand", None, |vm, _| Ok(Value::Float(vm.next_rand())));

        def!("rand_int", None, |vm, args| match (args.first(), args.get(1)) {
            (Some(Value::Int(lo)), Some(Value::Int(hi))) => {
                if hi < lo {
                    return Err(RtError::new("rand_int() high < low"));
                }
                let span = (*hi - *lo + 1) as f64;
                Ok(Value::Int(*lo + (vm.next_rand() * span) as i64))
            }
            _ => Err(RtError::new("rand_int() needs two ints")),
        });

        def!("seed", None, |vm, args| {
            if let Some(Value::Int(s)) = args.first() {
                vm.rng = (*s as u64) | 1;
            }
            Ok(Value::None)
        });

        def!("now_ms", None, |_, _| {
            let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            Ok(Value::Int(d.as_millis() as i64))
        });

        // ---- strings ----
        def!("upper", None, |_, args| match args.first() {
            Some(Value::Str(s)) => Ok(Value::Str(Rc::new(s.to_uppercase()))),
            Some(o) => Err(RtError::new(format!("upper() needs string, got {}", o.type_name()))),
            None => Err(RtError::new("upper() needs 1 argument")),
        });

        def!("lower", None, |_, args| match args.first() {
            Some(Value::Str(s)) => Ok(Value::Str(Rc::new(s.to_lowercase()))),
            Some(o) => Err(RtError::new(format!("lower() needs string, got {}", o.type_name()))),
            None => Err(RtError::new("lower() needs 1 argument")),
        });

        def!("trim", None, |_, args| match args.first() {
            Some(Value::Str(s)) => Ok(Value::Str(Rc::new(s.trim().to_string()))),
            Some(o) => Err(RtError::new(format!("trim() needs string, got {}", o.type_name()))),
            None => Err(RtError::new("trim() needs 1 argument")),
        });

        def!("chars", None, |_, args| match args.first() {
            Some(Value::Str(s)) => Ok(Value::Array(Rc::new(ArrayVal {
                items: RefCell::new(s.chars().map(|c| Value::Str(Rc::new(c.to_string()))).collect()),
                frozen: false,
            }))),
            Some(o) => Err(RtError::new(format!("chars() needs string, got {}", o.type_name()))),
            None => Err(RtError::new("chars() needs 1 argument")),
        });

        def!("starts_with", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Str(s)), Some(Value::Str(p))) => Ok(Value::Bool(s.starts_with(p.as_str()))),
            _ => Err(RtError::new("starts_with() needs two strings")),
        });

        def!("ends_with", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Str(s)), Some(Value::Str(p))) => Ok(Value::Bool(s.ends_with(p.as_str()))),
            _ => Err(RtError::new("ends_with() needs two strings")),
        });

        def!("split", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Str(s)), Some(Value::Str(sep))) => Ok(Value::Array(Rc::new(ArrayVal {
                items: RefCell::new(
                    s.split(sep.as_str()).map(|p| Value::Str(Rc::new(p.to_string()))).collect(),
                ),
                frozen: false,
            }))),
            _ => Err(RtError::new("split() needs (string, separator)")),
        });

        def!("join", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Array(a)), Some(Value::Str(sep))) => {
                let parts: Vec<String> = a.items.borrow().iter().map(|v| v.render()).collect();
                Ok(Value::Str(Rc::new(parts.join(sep.as_str()))))
            }
            _ => Err(RtError::new("join() needs (array, separator)")),
        });

        def!("replace", None, |_, args| match (args.first(), args.get(1), args.get(2)) {
            (Some(Value::Str(s)), Some(Value::Str(from)), Some(Value::Str(to))) => {
                Ok(Value::Str(Rc::new(s.replace(from.as_str(), to.as_str()))))
            }
            _ => Err(RtError::new("replace() needs (string, from, to)")),
        });

        // ---- arrays ----
        def!("contains", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Array(a)), Some(v)) => Ok(Value::Bool(a.items.borrow().iter().any(|x| x.render() == v.render()))),
            (Some(Value::Str(s)), Some(Value::Str(p))) => Ok(Value::Bool(s.contains(p.as_str()))),
            _ => Err(RtError::new("contains() needs (array|string, value)")),
        });

        def!("reverse", None, |_, args| match args.first() {
            Some(Value::Array(a)) => {
                if a.frozen {
                    return Err(RtError::new("cannot mutate an immutable array (declared with let)"));
                }
                a.items.borrow_mut().reverse();
                Ok(Value::None)
            }
            _ => Err(RtError::new("reverse() needs an array")),
        });

        def!("sort", None, |_, args| match args.first() {
            Some(Value::Array(a)) => {
                if a.frozen {
                    return Err(RtError::new("cannot mutate an immutable array (declared with let)"));
                }
                let mut items = a.items.borrow_mut();
                let all_int = items.iter().all(|v| matches!(v, Value::Int(_)));
                if all_int {
                    items.sort_by_key(|v| match v { Value::Int(n) => *n, _ => 0 });
                } else {
                    items.sort_by(|x, y| x.render().cmp(&y.render()));
                }
                Ok(Value::None)
            }
            _ => Err(RtError::new("sort() needs an array")),
        });

        def!("slice", None, |_, args| match (args.first(), args.get(1), args.get(2)) {
            (Some(Value::Array(a)), Some(Value::Int(lo)), Some(Value::Int(hi))) => {
                let items = a.items.borrow();
                let len = items.len() as i64;
                let lo = (*lo).max(0).min(len) as usize;
                let hi = (*hi).max(0).min(len) as usize;
                if lo > hi {
                    return Err(RtError::new("slice() start after end"));
                }
                Ok(Value::Array(Rc::new(ArrayVal {
                    items: RefCell::new(items[lo..hi].to_vec()),
                    frozen: false,
                })))
            }
            _ => Err(RtError::new("slice() needs (array, start, end)")),
        });

        def!("range", None, |_, args| match (args.first(), args.get(1)) {
            (Some(Value::Int(lo)), Some(Value::Int(hi))) => {
                if hi < lo {
                    return Err(RtError::new("range() end before start"));
                }
                if hi - lo > 10_000_000 {
                    return Err(RtError::new("range() too large (max 10M)"));
                }
                let items: Vec<Value> = (*lo..*hi).map(Value::Int).collect();
                Ok(Value::Array(Rc::new(ArrayVal {
                    items: RefCell::new(items),
                    frozen: false,
                })))
            }
            _ => Err(RtError::new("range() needs two ints")),
        });

        // ---- misc ----
        def!("type", None, |_, args| match args.first() {
            Some(v) => Ok(Value::Str(Rc::new(v.type_name().to_string()))),
            None => Err(RtError::new("type() needs 1 argument")),
        });

        def!("exit", None, |_, args| {
            let code = match args.first() { Some(Value::Int(n)) => *n, _ => 0 };
            let _ = std::io::stdout().flush();
            std::process::exit(code as i32);
        });
    }


    /// Run a top-level chunk in the interpreter. Top-level code works on
    /// globals, which the JIT does not lower; functions it calls still JIT.
    pub fn eval_chunk(&mut self, chunk: Rc<Chunk>) -> R<Value> {
        self.stack.clear();
        self.frames.clear();
        let base = self.stack.len();
        let n = chunk.n_locals as usize;
        self.stack.resize(base + n, Value::None);
        self.frames.push(Frame { chunk, ip: 0, base });
        self.step()
    }

    pub fn run(&mut self, chunk: Rc<Chunk>) -> R<Value> {
        self.eval_chunk(chunk)
    }

    fn enter(&mut self, chunk: Rc<Chunk>, base: usize) {
        let end = base + chunk.n_locals as usize;
        if self.stack.len() < end {
            self.stack.resize(end, Value::None);
        }
        self.frames.push(Frame { chunk, ip: 0, base });
    }

    pub fn call_fn(&mut self, name: &str, args: &[Value]) -> R<Value> {
        let id = match self.global_ids.get(name) {
            Some(id) => *id as usize,
            None => return Err(RtError::new(format!("undefined function '{}'", name))),
        };
        let f = match self.globals.get(id) {
            Some(v) => v.clone(),
            None => return Err(RtError::new(format!("undefined function '{}'", name))),
        };
        // host-registered natives are callable too (Engine::call / kaelo_call_*)
        if let Value::Native(n) = &f {
            return (n.0)(self, args);
        }
        let f = match f {
            Value::Func(f) => f,
            _ => return Err(RtError::new(format!("'{}' is not a function", name))),
        };
        if args.len() != f.n_params as usize {
            return Err(RtError::new(format!(
                "{}() expects {} argument(s), got {}",
                name,
                f.n_params,
                args.len()
            )));
        }
        let base = self.stack.len();
        for a in args {
            self.stack.push(a.clone());
        }
        self.enter(f.chunk.clone(), base);
        self.step()
    }

fn step(&mut self) -> R<Value> {
        let mut tick: u64 = 0;
        // frame state lives in locals on the hot path: writing ip back to the
        // frames Vec on every instruction costs more than the dispatch itself
        let mut fi = self.frames.len() - 1;
        let mut chunk = self.frames[fi].chunk.clone();
        let mut ip = self.frames[fi].ip;
        let mut base = self.frames[fi].base;
        loop {
            tick += 1;
            if tick & 0xFFFF == 0 {
                self.steps += tick;
                tick = 0;
                if self.steps > MAX_STEPS {
                    return Err(RtError::new("step limit exceeded (possible infinite loop)"));
                }
            }
            let op = match chunk.code.get(ip) {
                Some(op) => *op,
                None => return Ok(Value::None),
            };
            ip += 1;

            // hot path first: these dominate loop bodies, and keeping them in a
            // small match (instead of inside a 60-arm match that calls through
            // &mut self) lets the stack pointer and ip stay in registers
            match op {
                Op::Const(i) => {
                    let c = chunk.consts[i as usize].clone();
                    self.stack.push(c);
                    continue;
                }
                Op::Pop => {
                    if let Some(v) = self.stack.pop() {
                        discard(v);
                    }
                    continue;
                }
                Op::LoadLocal(s) => {
                    let v = self.stack.get(base + s as usize).cloned().unwrap_or(Value::None);
                    self.stack.push(v);
                    continue;
                }
                Op::StoreLocal(s) => {
                    let v = self.stack.pop().unwrap_or(Value::None);
                    let at = base + s as usize;
                    if at < self.stack.len() {
                        discard(std::mem::replace(&mut self.stack[at], v));
                    } else {
                        self.stack.push(v);
                    }
                    continue;
                }
                Op::LoadGlobal(g) => {
                    let v = self.globals.get(g as usize).cloned().unwrap_or(Value::None);
                    self.stack.push(v);
                    continue;
                }
                Op::StoreGlobal(g) if self.global_kind.get(g as usize) == Some(&2) => {
                    // declared `var`: the only case that needs no error check
                    let v = self.stack.pop().unwrap_or(Value::None);
                    discard(std::mem::replace(&mut self.globals[g as usize], v));
                    continue;
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                    let n = self.stack.len();
                    if n >= 2 {
                        if let (Value::Int(x), Value::Int(y)) = (&self.stack[n - 2], &self.stack[n - 1]) {
                            let v = int_binop(op, *x, *y)?;
                            // both operands are Int (no heap), so overwrite without dropping
                            self.stack.truncate_trivial(n - 1);
                            self.stack[n - 2] = v;
                            continue;
                        }
                    }
                    let b = self.stack.pop().unwrap_or(Value::None);
                    let a = self.stack.pop().unwrap_or(Value::None);
                    let v = self.binop(op, a, b)?;
                    self.stack.push(v);
                    continue;
                }
                Op::Jump(off) | Op::Loop(off) => {
                    ip = (ip as i32 + off) as usize;
                    continue;
                }
                Op::JumpIfFalse(off) => {
                    match self.stack.last() {
                        Some(Value::Bool(b)) => {
                            let b = *b;
                            self.stack.truncate_trivial(self.stack.len() - 1);
                            if !b {
                                ip = (ip as i32 + off) as usize;
                            }
                        }
                        _ => {
                            let a = self.stack.pop().unwrap_or(Value::None);
                            a.truthy()?;
                        }
                    }
                    continue;
                }
                _ => {}
            }

            let mut pc = Pc { fi, chunk, ip, base };
            let r = self.exec_cold(op, &mut pc);
            fi = pc.fi;
            chunk = pc.chunk;
            ip = pc.ip;
            base = pc.base;
            if let Some(v) = r? {
                return Ok(v);
            }
        }
    }

    #[inline(never)]
    fn exec_cold(&mut self, op: Op, pc: &mut Pc) -> R<Option<Value>> {
    match op {
        Op::IterNext(a_slot, i_slot, x_slot, off) => {
            let arr = self.stack.get(pc.base + a_slot as usize).cloned().unwrap_or(Value::None);
            let i = self.stack.get(pc.base + i_slot as usize).cloned().unwrap_or(Value::None);
            let items = match arr {
                Value::Array(a) => a,
                other => {
                    return Err(RtError::new(format!(
                        "for..in needs array or string, got {}",
                        other.type_name()
                    )))
                }
            };
            let n = match i {
                Value::Int(n) if n >= 0 => n as usize,
                _ => 0,
            };
            let len = items.items.borrow().len();
            if n >= len {
                pc.ip = (pc.ip as i32 + off) as usize;
                return Ok(None);
            }
            let v = items.items.borrow()[n].clone();
            let at = pc.base + x_slot as usize;
            if at < self.stack.len() {
                self.stack[at] = v;
            } else {
                self.stack.push(v);
            }
            return Ok(None);
        }
        Op::IncrLocal(slot) => {
            let at = pc.base + slot as usize;
            let cur = match self.stack.get(at) {
                Some(Value::Int(n)) => *n,
                _ => 0,
            };
            let next = cur
                .checked_add(1)
                .ok_or_else(|| RtError::new("integer overflow (checked arithmetic is on)"))?;
            if at < self.stack.len() {
                self.stack[at] = Value::Int(next);
            } else {
                self.stack.push(Value::Int(next));
            }
            return Ok(None);
        }
        // end of cold-match iterator arms
        Op::Const(i) => {
            let v = pc.chunk.consts[i as usize].clone();
            self.stack.push(v);
        }
        Op::Pop => {
            self.stack.pop();
        }
        Op::True => self.stack.push(Value::Bool(true)),
        Op::False => self.stack.push(Value::Bool(false)),
        Op::None => self.stack.push(Value::None),
        Op::Dup => {
            let v = self.stack.last().cloned().unwrap_or(Value::None);
            self.stack.push(v);
        }
        Op::LoadLocal(slot) => {
            let v = self.stack.get(pc.base + slot as usize).cloned().unwrap_or(Value::None);
            self.stack.push(v);
        }
        Op::StoreLocal(slot) => {
            let v = self.stack.pop().unwrap_or(Value::None);
            let at = pc.base + slot as usize;
            if at < self.stack.len() {
                self.stack[at] = v;
            } else {
                self.stack.push(v);
            }
        }
        Op::LoadGlobal(id) => {
            let v = self.globals.get(id as usize).cloned().unwrap_or(Value::None);
            self.stack.push(v);
        }
        Op::StoreGlobal(id) => {
            let v = self.stack.pop().unwrap_or(Value::None);
            let id = id as usize;
            self.ensure_global(id);
            if self.global_kind[id] == 0 {
                return Err(RtError::new(format!(
                    "undefined variable '{}'",
                    self.global_names.get(id).cloned().unwrap_or_else(|| Rc::from("?"))
                )));
            }
            if self.global_kind[id] == 1 {
                return Err(RtError::new(format!(
                    "cannot assign to '{}': declared with let (use var)",
                    self.global_names.get(id).cloned().unwrap_or_else(|| Rc::from("?"))
                )));
            }
            self.globals[id] = v;
            self.global_kind[id] = 2;
        }
        Op::StoreGlobalConst(id) => {
            let v = self.stack.pop().unwrap_or(Value::None);
            let id = id as usize;
            self.ensure_global(id);
            if self.global_kind[id] != 0 {
                return Err(RtError::new(format!(
                    "cannot reassign '{}': declared with let",
                    self.global_names.get(id).cloned().unwrap_or_else(|| Rc::from("?"))
                )));
            }
            self.globals[id] = v;
            self.global_kind[id] = 1;
        }
        Op::DefGlobal(id) => {
            let v = self.stack.pop().unwrap_or(Value::None);
            let id = id as usize;
            self.ensure_global(id);
            self.globals[id] = v;
            self.global_kind[id] = 2;
        }
        Op::AppendLocal(slot) => {
            let rhs = self.stack.pop().unwrap_or(Value::None);
            let at = pc.base + slot as usize;
            let mut slot_value = if at < self.stack.len() {
                std::mem::replace(&mut self.stack[at], Value::None)
            } else {
                Value::None
            };
            append_into(&mut slot_value, &rhs)?;
            self.stack[at] = slot_value.clone();
            self.stack.push(slot_value);
        }
        Op::AppendGlobal(id) => {
            let rhs = self.stack.pop().unwrap_or(Value::None);
            let id = id as usize;
            self.ensure_global(id);
            if self.global_kind[id] == 0 {
                return Err(RtError::new(format!(
                    "undefined variable '{}'",
                    self.global_names.get(id).cloned().unwrap_or_else(|| Rc::from("?"))
                )));
            }
            if self.global_kind[id] == 1 {
                return Err(RtError::new(format!(
                    "cannot assign to '{}': declared with let (use var)",
                    self.global_names.get(id).cloned().unwrap_or_else(|| Rc::from("?"))
                )));
            }
            let mut slot_value = std::mem::replace(&mut self.globals[id], Value::None);
            append_into(&mut slot_value, &rhs)?;
            self.globals[id] = slot_value.clone();
            self.stack.push(slot_value);
        }
        Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
            let b = self.stack.pop().unwrap_or(Value::None);
            let a = self.stack.pop().unwrap_or(Value::None);
            // integer fast path: the common case skips the generic binop
            if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
                let (x, y) = (*x, *y);
                let v = int_binop(op, x, y)?;
                self.stack.push(v);
                return Ok(None);
            }
            let v = self.binop(op, a, b)?;
            self.stack.push(v);
        }
        Op::Neg => {
            let a = self.stack.pop().unwrap_or(Value::None);
            let v = match a {
                Value::Int(i) => i.checked_neg().map(Value::Int).ok_or_else(|| RtError::new("integer overflow in negation"))?,
                Value::Float(f) => Value::Float(-f),
                other => return Err(RtError::new(format!("cannot negate {}", other.type_name()))),
            };
            self.stack.push(v);
        }
        Op::Not => {
            let a = self.stack.pop().unwrap_or(Value::None);
            let t = a.truthy()?;
            self.stack.push(Value::Bool(!t));
        }
        Op::Jump(off) => {
            pc.ip = (pc.ip as i32 + off) as usize;
        }
        Op::JumpIfFalse(off) => {
            let a = self.stack.pop().unwrap_or(Value::None);
            if !a.truthy()? {
                pc.ip = (pc.ip as i32 + off) as usize;
            }
        }
        Op::Loop(off) => {
            pc.ip = (pc.ip as i32 + off) as usize;
        }
        Op::Len => {
            let a = self.stack.pop().unwrap_or(Value::None);
            let n = match &a {
                Value::Str(s) => s.len() as i64,
                Value::Array(arr) => arr.items.borrow().len() as i64,
                other => return Err(RtError::new(format!("len needs string or array, got {}", other.type_name()))),
            };
            self.stack.push(Value::Int(n));
        }
        Op::Array(n, frozen) => {
            let mut items = Vec::with_capacity(n as usize);
            for _ in 0..n {
                items.push(self.stack.pop().unwrap_or(Value::None));
            }
            items.reverse();
            self.stack.push(Value::Array(Rc::new(ArrayVal { items: RefCell::new(items), frozen })));
        }
        Op::Struct(name_id, n) => {
            let name = pc.chunk.names[name_id as usize].to_string();
            let decl = match self.structs.get(&name) {
                Some(d) => d.clone(),
                None => return Err(RtError::new(format!("unknown struct '{}'", name))),
            };
            let mut vals = Vec::with_capacity(n as usize);
            for _ in 0..n {
                vals.push(self.stack.pop().unwrap_or(Value::None));
            }
            vals.reverse();
            let mut map = HashMap::new();
            for (i, f) in decl.iter().enumerate() {
                map.insert(f.clone(), vals.get(i).cloned().unwrap_or(Value::None));
            }
            self.stack.push(Value::Struct(Rc::new(RefCell::new(map))));
        }
        Op::Field(name_id) => {
            let name = pc.chunk.names[name_id as usize].to_string();
            let base_v = self.stack.pop().unwrap_or(Value::None);
            match base_v {
                Value::Struct(m) => {
                    let m = m.borrow();
                    match m.get(&name) {
                        Some(v) => self.stack.push(v.clone()),
                        None => return Err(RtError::new(format!("struct has no field '{}'", name))),
                    }
                }
                other => return Err(RtError::new(format!("cannot read field '{}' on {}", name, other.type_name()))),
            }
        }
        Op::FieldSet(name_id) => {
            let name = pc.chunk.names[name_id as usize].to_string();
            let val = self.stack.pop().unwrap_or(Value::None);
            let base_v = self.stack.pop().unwrap_or(Value::None);
            match base_v {
                Value::Struct(m) => {
                    let mut m = m.borrow_mut();
                    if !m.contains_key(&name) {
                        return Err(RtError::new(format!("struct has no field '{}'", name)));
                    }
                    m.insert(name, val.clone());
                }
                other => return Err(RtError::new(format!("cannot write field on {}", other.type_name()))),
            }
            self.stack.push(val);
        }
        Op::Index => {
            let idx = self.stack.pop().unwrap_or(Value::None);
            let base_v = self.stack.pop().unwrap_or(Value::None);
            match (base_v, idx) {
                (Value::Array(a), Value::Int(n)) => {
                    if n < 0 {
                        return Err(RtError::new(format!("negative index {}", n)));
                    }
                    let a = a.items.borrow();
                    match a.get(n as usize) {
                        Some(v) => self.stack.push(v.clone()),
                        None => return Err(RtError::new(format!("index out of bounds: {} (length {})", n, a.len()))),
                    }
                }
                (Value::Str(s), Value::Int(n)) => {
                    if n < 0 {
                        return Err(RtError::new(format!("negative index {}", n)));
                    }
                    let chars: Vec<char> = s.chars().collect();
                    match chars.get(n as usize) {
                        Some(c) => self.stack.push(Value::Str(Rc::new(c.to_string()))),
                        None => return Err(RtError::new(format!("index out of bounds: {} (length {})", n, chars.len()))),
                    }
                }
                (other, _) => return Err(RtError::new(format!("cannot index {}", other.type_name()))),
            }
        }
        Op::IndexSet => {
            let val = self.stack.pop().unwrap_or(Value::None);
            let idx = self.stack.pop().unwrap_or(Value::None);
            let base_v = self.stack.pop().unwrap_or(Value::None);
            match (base_v, idx) {
                (Value::Array(a), Value::Int(n)) => {
                    if a.frozen {
                        return Err(RtError::new("cannot mutate an immutable array (declared with let)"));
                    }
                    if n < 0 {
                        return Err(RtError::new(format!("negative index {}", n)));
                    }
                    let mut a = a.items.borrow_mut();
                    if n as usize >= a.len() {
                        return Err(RtError::new(format!("index out of bounds: {} (length {})", n, a.len())));
                    }
                    a[n as usize] = val.clone();
                }
                (other, _) => return Err(RtError::new(format!("cannot assign into {}", other.type_name()))),
            }
            self.stack.push(val);
        }
        Op::CallGlobal(gid, argc) => {
            // stack: [arg0 .. argN-1]
            let argc = argc as usize;
            let callee = self.globals.get(gid as usize).cloned().unwrap_or(Value::None);
            match callee {
                Value::Native(n) => match n.1 {
                    Some(Builtin::Len) if argc == 1 => {
                        let a = self.stack.pop().unwrap_or(Value::None);
                        let len = match &a {
                            Value::Str(s) => s.len() as i64,
                            Value::Array(arr) => arr.items.borrow().len() as i64,
                            other => {
                                return Err(RtError::new(format!(
                                    "len() needs string or array, got {}",
                                    other.type_name()
                                )))
                            }
                        };
                        self.stack.push(Value::Int(len));
                    }
                    Some(Builtin::Push) if argc == 2 => {
                        let v = self.stack.pop().unwrap_or(Value::None);
                        let a = self.stack.pop().unwrap_or(Value::None);
                        match a {
                            Value::Array(arr) => {
                                if arr.frozen {
                                    return Err(RtError::new(
                                        "cannot mutate an immutable array (declared with let)",
                                    ));
                                }
                                arr.items.borrow_mut().push(v);
                                self.stack.push(Value::None);
                            }
                            other => {
                                return Err(RtError::new(format!(
                                    "push() needs array, got {}",
                                    other.type_name()
                                )))
                            }
                        }
                    }
                    Some(Builtin::Pop) if argc == 1 => {
                        let a = self.stack.pop().unwrap_or(Value::None);
                        match a {
                            Value::Array(arr) => {
                                if arr.frozen {
                                    return Err(RtError::new(
                                        "cannot mutate an immutable array (declared with let)",
                                    ));
                                }
                                let out = arr.items.borrow_mut().pop().unwrap_or(Value::None);
                                self.stack.push(out);
                            }
                            other => {
                                return Err(RtError::new(format!(
                                    "pop() needs array, got {}",
                                    other.type_name()
                                )))
                            }
                        }
                    }
                    _ => {
                        let start = self.stack.len().saturating_sub(argc);
                        self.args_buf.clear();
                        self.args_buf.extend_from_slice(&self.stack[start..]);
                        self.stack.truncate(start);
                        let buf = std::mem::take(&mut self.args_buf);
                        let v = (n.0)(self, &buf);
                        self.args_buf = buf;
                        self.stack.push(v?);
                    }
                },
                Value::Func(f) => {
                    if argc != f.n_params as usize {
                        return Err(RtError::new(format!(
                            "{}() expects {} argument(s), got {}",
                            f.name, f.n_params, argc
                        )));
                    }
                    // native call when this function has been compiled and
                    // every argument is an int
                    let cached: Option<Option<Rc<crate::jit::JitCode>>> =
                        f.jit.borrow().clone();
                    let code_opt: Option<Rc<crate::jit::JitCode>> = if self.jit_enabled {
                        match cached {
                            Some(c) => c,
                            None => {
                                let c = crate::jit::compile(&f.chunk, argc, &self.jit_callable(&f));
                                let rc = c.map(Rc::new);
                                *f.jit.borrow_mut() = Some(rc.clone());
                                self.rebuild_jit_table();
                                rc
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(code) = code_opt {
                        if argc == f.n_params as usize
                            && self.stack[self.stack.len() - argc..]
                                .iter()
                                .all(|v| matches!(v, Value::Int(_)))
                        {
                            let mut argv: Vec<i64> = Vec::with_capacity(argc);
                            for v in &self.stack[self.stack.len() - argc..] {
                                if let Value::Int(n) = v {
                                    argv.push(*n);
                                }
                            }
                            for _ in 0..argc {
                                self.stack.pop();
                            }
                            let out = unsafe {
                                code.call(&argv, self.jit_table.as_ptr())
                            };
                            self.stack.push(Value::Int(out));
                            return Ok(None);
                        }
                    }
                    self.frames[pc.fi].ip = pc.ip;
                    let new_base = self.stack.len() - argc;
                    let callee_chunk = f.chunk.clone();
                    self.enter(callee_chunk, new_base);
                    pc.fi = self.frames.len() - 1;
                    pc.chunk = self.frames[pc.fi].chunk.clone();
                    pc.ip = self.frames[pc.fi].ip;
                    pc.base = self.frames[pc.fi].base;
                }
                other => {
                    return Err(RtError::new(format!("{} is not callable", other.type_name())));
                }
            }
        }
        Op::Call(argc) => {
            // stack layout at the call: [arg0 .. argN-1, callee]
            let argc = argc as usize;
            let callee = match self.stack.pop() {
                Some(c) => c,
                None => return Err(RtError::new("stack underflow at call")),
            };
            match callee {
                Value::Native(n) => match n.1 {
                    // inlined: the indirect call plus the argument buffer
                    // costs more than the work these three do
                    Some(Builtin::Len) if argc == 1 => {
                        let a = self.stack.pop().unwrap_or(Value::None);
                        let len = match &a {
                            Value::Str(s) => s.len() as i64,
                            Value::Array(arr) => arr.items.borrow().len() as i64,
                            other => {
                                return Err(RtError::new(format!(
                                    "len() needs string or array, got {}",
                                    other.type_name()
                                )))
                            }
                        };
                        self.stack.push(Value::Int(len));
                    }
                    Some(Builtin::Push) if argc == 2 => {
                        let v = self.stack.pop().unwrap_or(Value::None);
                        let a = self.stack.pop().unwrap_or(Value::None);
                        match a {
                            Value::Array(arr) => {
                                if arr.frozen {
                                    return Err(RtError::new(
                                        "cannot mutate an immutable array (declared with let)",
                                    ));
                                }
                                arr.items.borrow_mut().push(v);
                                self.stack.push(Value::None);
                            }
                            other => {
                                return Err(RtError::new(format!(
                                    "push() needs array, got {}",
                                    other.type_name()
                                )))
                            }
                        }
                    }
                    Some(Builtin::Pop) if argc == 1 => {
                        let a = self.stack.pop().unwrap_or(Value::None);
                        match a {
                            Value::Array(arr) => {
                                if arr.frozen {
                                    return Err(RtError::new(
                                        "cannot mutate an immutable array (declared with let)",
                                    ));
                                }
                                let out = arr.items.borrow_mut().pop().unwrap_or(Value::None);
                                self.stack.push(out);
                            }
                            other => {
                                return Err(RtError::new(format!(
                                    "pop() needs array, got {}",
                                    other.type_name()
                                )))
                            }
                        }
                    }
                    _ => {
                    let start = self.stack.len().saturating_sub(argc);
                    self.args_buf.clear();
                    self.args_buf.extend_from_slice(&self.stack[start..]);
                    self.stack.truncate(start);
                    let buf = std::mem::take(&mut self.args_buf);
                    let v = (n.0)(self, &buf);
                    self.args_buf = buf;
                    self.stack.push(v?);
                    }
                },
                Value::Func(f) => {
                    if argc != f.n_params as usize {
                        return Err(RtError::new(format!(
                            "{}() expects {} argument(s), got {}",
                            f.name, f.n_params, argc
                        )));
                    }
                    // native call when this function has been compiled and
                    // every argument is an int
                    // outer None = never tried; Some(None) = tried, not
                    // compilable; Some(Some(code)) = compiled
                    let cached: Option<Option<Rc<crate::jit::JitCode>>> =
                        f.jit.borrow().clone();
                    let code_opt: Option<Rc<crate::jit::JitCode>> = if self.jit_enabled {
                        match cached {
                            Some(c) => c,
                            None => {
                                let c = crate::jit::compile(&f.chunk, argc, &self.jit_callable(&f));
                                let rc = c.map(Rc::new);
                                *f.jit.borrow_mut() = Some(rc.clone());
                                // the new pointer must be visible to anything
                                // that calls it, including itself
                                self.rebuild_jit_table();
                                rc
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(code) = code_opt {
                        if argc == f.n_params as usize
                            && self.stack[self.stack.len() - argc..]
                                .iter()
                                .all(|v| matches!(v, Value::Int(_)))
                        {
                            let mut argv: Vec<i64> = Vec::with_capacity(argc);
                            for v in &self.stack[self.stack.len() - argc..] {
                                if let Value::Int(n) = v {
                                    argv.push(*n);
                                }
                            }
                            for _ in 0..argc {
                                self.stack.pop();
                            }
                            let out = unsafe {
                                code.call(&argv, self.jit_table.as_ptr())
                            };
                            self.stack.push(Value::Int(out));
                            return Ok(None);
                        }
                    }
                    self.frames[pc.fi].ip = pc.ip;
                    let new_base = self.stack.len() - argc;
                    let callee_chunk = f.chunk.clone();
                    self.enter(callee_chunk, new_base);
                    pc.fi = self.frames.len() - 1;
                    pc.chunk = self.frames[pc.fi].chunk.clone();
                    pc.ip = self.frames[pc.fi].ip;
                    pc.base = self.frames[pc.fi].base;
                }
                other => {
                    return Err(RtError::new(format!("{} is not callable", other.type_name())));
                }
            }
        }
        Op::Return => {
            let ret = self.stack.pop().unwrap_or(Value::None);
            let frame = self.frames.pop().unwrap();
            self.stack.truncate(frame.base);
            self.stack.push(ret.clone());
            if self.frames.is_empty() {
                return Ok(Some(ret));
            }
            pc.fi = self.frames.len() - 1;
            pc.chunk = self.frames[pc.fi].chunk.clone();
            pc.ip = self.frames[pc.fi].ip;
            pc.base = self.frames[pc.fi].base;
        }
    }
        Ok(None)
    }

    #[inline(never)]
    fn binop(&mut self, op: Op, mut a: Value, b: Value) -> R<Value> {
        // string append: grow in place when this value owns the only reference,
        // which turns `s = s + "ab"` in a loop from O(n^2) into amortised growth
        if matches!(op, Op::Add) {
            if let (Value::Str(x), Value::Str(_)) = (&mut a, &b) {
                if let Some(buf) = Rc::get_mut(x) {
                    let extra = match &b {
                        Value::Str(y) => y.to_string(),
                        _ => String::new(),
                    };
                    buf.push_str(&extra);
                    return Ok(a);
                }
            }
        }
        use Op::*;
        match (&a, &b) {
            (Value::Int(x), Value::Int(y)) => {
                let v = match op {
                    Add => x.checked_add(*y),
                    Sub => x.checked_sub(*y),
                    Mul => x.checked_mul(*y),
                    Div => {
                        if *y == 0 {
                            return Err(RtError::new("division by zero"));
                        }
                        x.checked_div(*y)
                    }
                    Mod => {
                        if *y == 0 {
                            return Err(RtError::new("modulo by zero"));
                        }
                        x.checked_rem(*y)
                    }
                    Eq => return Ok(Value::Bool(x == y)),
                    Ne => return Ok(Value::Bool(x != y)),
                    Lt => return Ok(Value::Bool(x < y)),
                    Le => return Ok(Value::Bool(x <= y)),
                    Gt => return Ok(Value::Bool(x > y)),
                    Ge => return Ok(Value::Bool(x >= y)),
                    _ => return Err(RtError::new("bad opcode")),
                };
                v.map(Value::Int).ok_or_else(|| RtError::new("integer overflow (checked arithmetic is on)"))
            }
            (Value::Float(x), Value::Float(y)) => Ok(Value::Float(match op {
                Add => x + y,
                Sub => x - y,
                Mul => x * y,
                Div => {
                    if *y == 0.0 {
                        return Err(RtError::new("division by zero"));
                    }
                    x / y
                }
                Mod => x % y,
                Eq => return Ok(Value::Bool(x == y)),
                Ne => return Ok(Value::Bool(x != y)),
                Lt => return Ok(Value::Bool(x < y)),
                Le => return Ok(Value::Bool(x <= y)),
                Gt => return Ok(Value::Bool(x > y)),
                Ge => return Ok(Value::Bool(x >= y)),
                _ => return Err(RtError::new("bad opcode")),
            })),
            (Value::Str(x), Value::Str(y)) => match op {
                Add => Ok(Value::Str(Rc::new(format!("{}{}", x, y)))),
                Eq => Ok(Value::Bool(x == y)),
                Ne => Ok(Value::Bool(x != y)),
                Lt => Ok(Value::Bool(x < y)),
                Le => Ok(Value::Bool(x <= y)),
                Gt => Ok(Value::Bool(x > y)),
                Ge => Ok(Value::Bool(x >= y)),
                _ => Err(RtError::new("string does not support this operator")),
            },
            (Value::Bool(x), Value::Bool(y)) => match op {
                Eq => Ok(Value::Bool(x == y)),
                Ne => Ok(Value::Bool(x != y)),
                _ => Err(RtError::new("bool does not support this operator")),
            },
            (Value::None, Value::None) => match op {
                Eq => Ok(Value::Bool(true)),
                Ne => Ok(Value::Bool(false)),
                _ => Err(RtError::new("none does not support this operator")),
            },
            _ => Err(RtError::new(format!(
                "operator {:?} not defined for {} and {}",
                op,
                a.type_name(),
                b.type_name()
            ))),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn eval(src: &str) -> i64 {
        let prog = crate::parser::parse(src).expect("parse");
        let mut c = crate::compiler::Compiler::new();
        let compiled = c.compile(&prog).expect("compile");
        let mut vm = Vm::new();
        vm.jit_enabled = true;
        vm.structs = compiled.structs.clone();
        let mut fns = compiled.fns;
        for f in fns.iter_mut() {
            vm.link(&mut f.chunk);
        }
        let mut main = compiled.chunk;
        vm.link(&mut main);
        for f in fns {
            let obj = FuncObj {
                name: Rc::from(f.name.as_str()),
                chunk: Rc::new(f.chunk),
                n_params: f.params.len() as u32,
                jit: RefCell::new(None),
            };
            main.consts[f.const_idx] = Value::Func(Rc::new(obj));
        }
        match vm.run(Rc::new(main)).expect("run") {
            Value::Int(n) => n,
            other => panic!("expected int, got {}", other.type_name()),
        }
    }

    #[test]
    fn jit_top_level_while() {
        assert_eq!(eval("var s = 0; var i = 0; while i < 10000000 { s = s + i; i = i + 1; } s;"), 49999995000000);
    }

    #[test]
    fn jit_nested_loops() {
        assert_eq!(eval("var t = 0; var y = 0; while y < 100 { var x = 0; while x < 100 { t = t + x * y; x = x + 1; } y = y + 1; } t;"), 24502500);
    }

    #[test]
    fn jit_fn_call() {
        assert_eq!(eval("fn add(a, b) { return a + b; } add(20, 22);"), 42);
    }

    #[test]
    fn jit_eval_division_by_zero() {
        let r = std::panic::catch_unwind(|| eval("var x = 1 / 0; 0"));
        assert!(r.is_err(), "interpreter fallback must surface the error");
    }
}
