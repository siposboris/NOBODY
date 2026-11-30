//! Experimental Phase 4 bytecode compiler + verifier + deterministic stack VM.
//!
//! This is an IN-MEMORY, integer-and-boolean subset, not a portable file format,
//! native compiler, security sandbox, or self-hosting implementation.
//! Unsupported programs fail explicitly rather than falling back to Python
//! or to the existing AST evaluator.
use crate::ir::{IrExpr, IrStatement, Module, Name};
use crate::{lower_source, Diagnostic};
use std::collections::BTreeMap;

pub const BYTECODE_VERSION: &str = "nobody.bytecode.experimental.v1";
const MAX_INSTRUCTIONS: usize = 10_000;
const MAX_STACK: usize = 1024;
const MAX_OUTPUT: usize = 1_048_576;
const MAX_EXPR_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instruction {
    Push(i128),
    PushFloat(u64),
    PushBool(bool),
    PushText(String),
    PushNull,
    Load(usize),
    Define(usize),
    Store(usize),
    Add,
    Sub,
    Mul,
    FloorDiv,
    Mod,
    Div,
    Neg,
    Not,
    TextLen,
    MakeList(usize),
    Index,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Jump(usize),
    JumpIfFalse(usize),
    // A signed range keeps current/stop/step in compiler-owned slots.
    // Check verifies a nonzero step; Advance exits on i128 overflow.
    RangeCheck {
        current: usize,
        stop: usize,
        step: usize,
        exit: usize,
    },
    RangeAdvance {
        current: usize,
        step: usize,
        exit: usize,
    },
    Drop,
    Print(usize),
    Call {
        function: usize,
        argc: usize,
    },
    Return,
    Halt,
}

/// Supported runtime primitive signatures in the experimental bytecode VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    Int,
    Float,
    Bool,
    Str,
}

impl ValueType {
    fn from_annotation(value: &str) -> Result<Self, Diagnostic> {
        match value {
            "int" => Ok(Self::Int),
            "float" => Ok(Self::Float),
            "bool" => Ok(Self::Bool),
            "str" => Ok(Self::Str),
            _ => Err(unsupported(format!(
                "Bytecode functions currently support int/float/bool/str annotations, not {value:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledFunction {
    pub name: String,
    pub arity: usize,
    pub slots: usize,
    // Each function argument has an independently serialized optional type.
    pub parameter_types: Vec<Option<ValueType>>,
    pub return_type: Option<ValueType>,
    pub code: Vec<Instruction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bytecode {
    pub version: &'static str,
    pub slots: usize,
    pub code: Vec<Instruction>,
    pub functions: Vec<CompiledFunction>,
}

fn diagnostic(code: u16, detail: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code,
        line: 0,
        column: 0,
        detail: detail.into(),
        repair:
            "Use the documented integer bytecode subset; verify the program before executing it.",
    }
}

fn unsupported(detail: impl Into<String>) -> Diagnostic {
    diagnostic(4004, detail)
}

/// Fold only side-effect-free integer literals using checked arithmetic.
/// Returning None retains normal bytecode execution (and its overflow error).
/// No variables, calls, floats, text, booleans or division are optimized.
fn folded_integer(expr: &IrExpr, depth: usize) -> Option<i128> {
    if depth > MAX_EXPR_DEPTH {
        return None;
    }
    match expr {
        IrExpr::Number(value) => {
            if !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'_')
            {
                return None;
            }
            value.replace('_', "").parse::<i128>().ok()
        }
        IrExpr::Unary { op, value } => {
            let number = folded_integer(value, depth + 1)?;
            match op.as_str() {
                "+" => Some(number),
                "-" => number.checked_neg(),
                _ => None,
            }
        }
        IrExpr::Binary { op, lhs, rhs } => {
            let left = folded_integer(lhs, depth + 1)?;
            let right = folded_integer(rhs, depth + 1)?;
            match op.as_str() {
                "+" => left.checked_add(right),
                "-" => left.checked_sub(right),
                "*" => left.checked_mul(right),
                _ => None,
            }
        }
        _ => None,
    }
}

struct Compiler {
    code: Vec<Instruction>,
    // Lexical scope maps prevent a branch-local name from leaking after the
    // block. Every declaration gets a fresh slot, even inside a loop.
    scopes: Vec<BTreeMap<String, usize>>,
    slots: usize,
    loops: Vec<LoopContext>,
    function_ids: BTreeMap<String, usize>,
    functions: Vec<CompiledFunction>,
    in_function: bool,
}

struct LoopContext {
    continue_target: usize,
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

impl Compiler {
    fn emit(&mut self, instruction: Instruction) -> Result<(), Diagnostic> {
        if self.code.len() >= MAX_INSTRUCTIONS {
            return Err(diagnostic(4005, "Bytecode instruction budget exceeded"));
        }
        self.code.push(instruction);
        Ok(())
    }

    fn mark(&self) -> usize {
        self.code.len()
    }

    fn patch(&mut self, position: usize, target: usize) -> Result<(), Diagnostic> {
        if target >= MAX_INSTRUCTIONS {
            return Err(diagnostic(
                4005,
                "Bytecode jump target exceeds instruction budget",
            ));
        }
        match self.code.get_mut(position) {
            Some(Instruction::Jump(address) | Instruction::JumpIfFalse(address)) => {
                *address = target;
                Ok(())
            }
            Some(Instruction::RangeCheck { exit, .. } | Instruction::RangeAdvance { exit, .. }) => {
                *exit = target;
                Ok(())
            }
            _ => Err(unsupported("Bytecode branch patch location is invalid")),
        }
    }

    fn temp(&mut self) -> Result<usize, Diagnostic> {
        if self.slots >= MAX_STACK {
            return Err(diagnostic(4005, "Bytecode slot budget exceeded"));
        }
        let slot = self.slots;
        self.slots += 1;
        Ok(slot)
    }

    fn variable(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    fn block(&mut self, body: &[IrStatement]) -> Result<(), Diagnostic> {
        self.scopes.push(BTreeMap::new());
        let result = body
            .iter()
            .try_for_each(|statement| self.statement(statement));
        self.scopes.pop();
        result
    }

    fn expression(&mut self, expression: &IrExpr, depth: usize) -> Result<(), Diagnostic> {
        if depth > MAX_EXPR_DEPTH {
            return Err(diagnostic(4005, "Bytecode expression depth exceeded"));
        }
        if matches!(expression, IrExpr::Binary { .. } | IrExpr::Unary { .. }) {
            if let Some(value) = folded_integer(expression, depth) {
                return self.emit(Instruction::Push(value));
            }
        }
        match expression {
            IrExpr::Number(text) => {
                if !text.bytes().all(|ch| ch.is_ascii_digit() || ch == b'_') {
                    let value = text
                        .replace('_', "")
                        .parse::<f64>()
                        .map_err(|_| unsupported("Invalid floating-point literal"))?;
                    if !value.is_finite() {
                        return Err(diagnostic(4003, "Non-finite floating-point literal"));
                    }
                    return self.emit(Instruction::PushFloat(value.to_bits()));
                }
                let value = text
                    .replace('_', "")
                    .parse::<i128>()
                    .map_err(|_| diagnostic(4003, "Integer literal outside signed i128 range"))?;
                self.emit(Instruction::Push(value))
            }
            IrExpr::List(items) => {
                for item in items {
                    self.expression(item, depth + 1)?;
                }
                self.emit(Instruction::MakeList(items.len()))
            }
            IrExpr::Index { target, index } => {
                self.expression(target, depth + 1)?;
                self.expression(index, depth + 1)?;
                self.emit(Instruction::Index)
            }
            IrExpr::Boolean(value) => self.emit(Instruction::PushBool(*value)),
            IrExpr::String(text) => {
                let decoded = crate::evaluator::literal_text(text)?;
                if decoded.len() > MAX_OUTPUT {
                    return Err(diagnostic(4005, "Bytecode text literal exceeds 1 MiB"));
                }
                self.emit(Instruction::PushText(decoded))
            }
            IrExpr::Call { callee, args }
                if matches!(callee.as_ref(), IrExpr::Name(Name::Builtin("len"))) =>
            {
                if args.len() != 1 {
                    return Err(diagnostic(
                        4007,
                        format!("len expects one argument, got {}", args.len()),
                    ));
                }
                self.expression(&args[0], depth + 1)?;
                self.emit(Instruction::TextLen)
            }
            IrExpr::Call { callee, args } => {
                let IrExpr::Name(Name::User(name)) = callee.as_ref() else {
                    return Err(unsupported("Bytecode only calls declared named functions"));
                };
                let function = *self
                    .function_ids
                    .get(name)
                    .ok_or_else(|| diagnostic(4001, format!("Unknown function {name:?}")))?;
                let expected = self.functions[function].arity;
                if args.len() != expected {
                    return Err(diagnostic(
                        4007,
                        format!(
                            "Function {name:?} expects {expected} argument(s), received {}",
                            args.len()
                        ),
                    ));
                }
                for arg in args {
                    self.expression(arg, depth + 1)?;
                }
                self.emit(Instruction::Call {
                    function,
                    argc: args.len(),
                })
            }

            IrExpr::Name(Name::User(name)) => {
                let slot = self
                    .variable(name)
                    .ok_or_else(|| diagnostic(4001, format!("Unknown variable {name:?}")))?;
                self.emit(Instruction::Load(slot))
            }
            IrExpr::Unary { op, value } => {
                self.expression(value, depth + 1)?;
                match op.as_str() {
                    "+" => Ok(()),
                    "-" => self.emit(Instruction::Neg),
                    "not" => self.emit(Instruction::Not),
                    _ => Err(unsupported(format!(
                        "Unsupported bytecode unary operator {op:?}"
                    ))),
                }
            }
            IrExpr::Binary { op, lhs, rhs } if op == "and" || op == "or" => {
                self.expression(lhs, depth + 1)?;
                // JumpIfFalse consumes and validates the left boolean.
                // Invert it for OR so both operators use the same branch shape.
                if op == "or" {
                    self.emit(Instruction::Not)?;
                }
                let short_circuit = self.mark();
                self.emit(Instruction::JumpIfFalse(usize::MAX))?;
                self.expression(rhs, depth + 1)?;
                // Validate the evaluated right operand without changing its value.
                self.emit(Instruction::Not)?;
                self.emit(Instruction::Not)?;
                let exit = self.mark();
                self.emit(Instruction::Jump(usize::MAX))?;
                self.patch(short_circuit, self.mark())?;
                self.emit(Instruction::PushBool(op == "or"))?;
                self.patch(exit, self.mark())
            }
            IrExpr::Binary { op, lhs, rhs } => {
                let instruction = match op.as_str() {
                    "+" => Instruction::Add,
                    "-" => Instruction::Sub,
                    "*" => Instruction::Mul,
                    "/" => Instruction::Div,
                    "//" => Instruction::FloorDiv,
                    "%" => Instruction::Mod,
                    "==" => Instruction::Eq,
                    "!=" => Instruction::Ne,
                    "<" => Instruction::Lt,
                    "<=" => Instruction::Le,
                    ">" => Instruction::Gt,
                    ">=" => Instruction::Ge,
                    _ => {
                        return Err(unsupported(format!(
                            "Unsupported bytecode binary operator {op:?}"
                        )))
                    }
                };
                self.expression(lhs, depth + 1)?;
                self.expression(rhs, depth + 1)?;
                self.emit(instruction)
            }
            _ => Err(unsupported("Bytecode expression type not yet implemented")),
        }
    }

    fn sequence_for(
        &mut self,
        variable: &str,
        iterable: &IrExpr,
        body: &[IrStatement],
    ) -> Result<(), Diagnostic> {
        // Snapshot the immutable sequence once. Reassigning its source variable
        // inside the body must not change the remaining iteration.
        self.expression(iterable, 0)?;
        let sequence = self.temp()?;
        self.emit(Instruction::Define(sequence))?;
        let length = self.temp()?;
        self.emit(Instruction::Load(sequence))?;
        self.emit(Instruction::TextLen)?;
        self.emit(Instruction::Define(length))?;
        let index = self.temp()?;
        self.emit(Instruction::Push(0))?;
        self.emit(Instruction::Define(index))?;

        let iterator = self.temp()?;
        self.scopes.push(BTreeMap::new());
        self.scopes
            .last_mut()
            .expect("sequence scope exists")
            .insert(variable.to_owned(), iterator);
        let start = self.mark();
        self.emit(Instruction::Load(index))?;
        self.emit(Instruction::Load(length))?;
        self.emit(Instruction::Lt)?;
        let exit = self.mark();
        self.emit(Instruction::JumpIfFalse(usize::MAX))?;
        self.emit(Instruction::Load(sequence))?;
        self.emit(Instruction::Load(index))?;
        self.emit(Instruction::Index)?;
        self.emit(Instruction::Define(iterator))?;

        self.loops.push(LoopContext {
            continue_target: usize::MAX,
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        let result = self.block(body);
        let control = self.loops.pop().expect("sequence loop context exists");
        self.scopes.pop();
        result?;

        let advance = self.mark();
        for jump in control.continues {
            self.patch(jump, advance)?;
        }
        self.emit(Instruction::Load(index))?;
        self.emit(Instruction::Push(1))?;
        self.emit(Instruction::Add)?;
        self.emit(Instruction::Store(index))?;
        self.emit(Instruction::Jump(start))?;
        let end = self.mark();
        self.patch(exit, end)?;
        for jump in control.breaks {
            self.patch(jump, end)?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: &IrStatement) -> Result<(), Diagnostic> {
        match statement {
            IrStatement::Let { name, type_name: None, expr } => {
                if self.scopes.last().is_some_and(|scope| scope.contains_key(name)) {
                    return Err(unsupported(format!("Duplicate declaration {name:?}")));
                }
                self.expression(expr, 0)?;
                let slot = self.temp()?;
                self.emit(Instruction::Define(slot))?;
                self.scopes.last_mut().expect("compiler root scope exists")
                    .insert(name.clone(), slot);
                Ok(())
            }
            IrStatement::Assign { name, expr } => {
                let slot = self.variable(name).ok_or_else(|| {
                    diagnostic(4001, format!("Unknown assignment target {name:?}"))
                })?;
                self.expression(expr, 0)?;
                self.emit(Instruction::Store(slot))
            }
            IrStatement::Expression(IrExpr::Call { callee, args })
                if matches!(callee.as_ref(), IrExpr::Name(Name::Builtin("print"))) =>
            {
                for arg in args {
                    self.expression(arg, 0)?;
                }
                self.emit(Instruction::Print(args.len()))
            }
            IrStatement::Expression(expr) => {
                self.expression(expr, 0)?;
                self.emit(Instruction::Drop)
            }
            IrStatement::If { branches, otherwise } => {
                let mut exits = Vec::with_capacity(branches.len());
                for (condition, body) in branches {
                    self.expression(condition, 0)?;
                    let skip = self.mark();
                    self.emit(Instruction::JumpIfFalse(usize::MAX))?;
                    self.block(body)?;
                    let exit = self.mark();
                    self.emit(Instruction::Jump(usize::MAX))?;
                    exits.push(exit);
                    self.patch(skip, self.mark())?;
                }
                if let Some(body) = otherwise {
                    self.block(body)?;
                }
                let end = self.mark();
                for exit in exits {
                    self.patch(exit, end)?;
                }
                Ok(())
            }
            IrStatement::While { condition, body } => {
                let start = self.mark();
                self.expression(condition, 0)?;
                let exit = self.mark();
                self.emit(Instruction::JumpIfFalse(usize::MAX))?;
                self.loops.push(LoopContext {
                    continue_target: start,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                let result = self.block(body);
                let control = self.loops.pop().expect("loop context exists");
                result?;
                self.emit(Instruction::Jump(start))?;
                let end = self.mark();
                self.patch(exit, end)?;
                for branch in control.breaks {
                    self.patch(branch, end)?;
                }
                Ok(())
            }
            IrStatement::For {
                variable,
                iterable,
                body,
            } => {
                let args = match iterable {
                    IrExpr::Call { callee, args }
                        if matches!(callee.as_ref(), IrExpr::Name(Name::Builtin("range"))) =>
                    {
                        args
                    }
                    _ => return self.sequence_for(variable, iterable, body),
                };
                if !(1..=3).contains(&args.len()) {
                    return Err(unsupported("range requires one, two or three integer arguments"));
                }

                // Evaluate range arguments in source order and exactly once.
                // Hidden slots are deliberately unreachable from user source.
                let mut argument_slots = Vec::with_capacity(args.len());
                for arg in args {
                    self.expression(arg, 0)?;
                    let slot = self.temp()?;
                    self.emit(Instruction::Define(slot))?;
                    argument_slots.push(slot);
                }

                let current = self.temp()?;
                let stop = self.temp()?;
                let step = self.temp()?;
                match argument_slots.as_slice() {
                    [end] => {
                        self.emit(Instruction::Push(0))?;
                        self.emit(Instruction::Define(current))?;
                        self.emit(Instruction::Load(*end))?;
                        self.emit(Instruction::Define(stop))?;
                    }
                    [start, end] | [start, end, _] => {
                        self.emit(Instruction::Load(*start))?;
                        self.emit(Instruction::Define(current))?;
                        self.emit(Instruction::Load(*end))?;
                        self.emit(Instruction::Define(stop))?;
                    }
                    _ => unreachable!("range argument arity checked"),
                }
                if let [_, _, stride] = argument_slots.as_slice() {
                    self.emit(Instruction::Load(*stride))?;
                } else {
                    self.emit(Instruction::Push(1))?;
                }
                self.emit(Instruction::Define(step))?;

                // The loop's iterator shadows an outer binding and is never
                // visible after the loop. Body declarations have a child scope.
                self.scopes.push(BTreeMap::new());
                let iterator = self.temp()?;
                self.scopes.last_mut().expect("range scope exists")
                    .insert(variable.clone(), iterator);

                let start = self.mark();
                self.emit(Instruction::RangeCheck {
                    current,
                    stop,
                    step,
                    exit: usize::MAX,
                })?;
                self.emit(Instruction::Load(current))?;
                self.emit(Instruction::Define(iterator))?;

                self.loops.push(LoopContext {
                    continue_target: usize::MAX,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                let result = self.block(body);
                let loop_context = self.loops.pop().expect("range loop context exists");
                self.scopes.pop();
                result?;

                let advance = self.mark();
                for jump in loop_context.continues {
                    self.patch(jump, advance)?;
                }
                self.emit(Instruction::RangeAdvance {
                    current,
                    step,
                    exit: usize::MAX,
                })?;
                let advance_instruction = advance;
                self.emit(Instruction::Jump(start))?;
                let end = self.mark();
                self.patch(start, end)?;
                self.patch(advance_instruction, end)?;
                for jump in loop_context.breaks {
                    self.patch(jump, end)?;
                }
                Ok(())
            }
            IrStatement::Function {
                name, parameters, parameter_types, return_type, body,
            } => {
                if parameters.len() != parameter_types.len() {
                    return Err(unsupported("Function signature parameter metadata is inconsistent"));
                }
                let expected_types = parameter_types
                    .iter()
                    .map(|ty| ty.as_deref().map(ValueType::from_annotation).transpose())
                    .collect::<Result<Vec<_>, _>>()?;
                let expected_return = return_type.as_deref()
                    .map(ValueType::from_annotation)
                    .transpose()?;
                if self.in_function || self.scopes.len() != 1 {
                    return Err(unsupported("Nested bytecode functions and closures are not supported"));
                }
                if self.function_ids.contains_key(name) || self.variable(name).is_some() {
                    return Err(unsupported(format!("Duplicate function declaration {name:?}")));
                }
                if parameters.len() > MAX_STACK {
                    return Err(diagnostic(4005, "Function has too many parameters"));
                }
                let mut locals = BTreeMap::new();
                for (index, parameter) in parameters.iter().enumerate() {
                    if locals.insert(parameter.clone(), index).is_some() {
                        return Err(unsupported("Duplicate function parameter"));
                    }
                }
                // Register the function before compiling its body so direct
                // recursion resolves to a stable id. Forward calls remain unsupported.
                let id = self.functions.len();
                self.functions.push(CompiledFunction {
                    name: name.clone(),
                    arity: parameters.len(),
                    slots: parameters.len(),
                    parameter_types: expected_types,
                    return_type: expected_return,
                    code: Vec::new(),
                });
                self.function_ids.insert(name.clone(), id);
                // A function sees its parameters, locals, earlier functions and itself;
                // it never borrows caller locals.
                let mut child = Compiler {
                    code: Vec::new(),
                    scopes: vec![locals],
                    slots: parameters.len(),
                    loops: Vec::new(),
                    function_ids: self.function_ids.clone(),
                    functions: self.functions.clone(),
                    in_function: true,
                };
                for stmt in body {
                    child.statement(stmt)?;
                }
                child.emit(Instruction::PushNull)?;
                child.emit(Instruction::Return)?;
                self.functions[id].slots = child.slots;
                self.functions[id].code = child.code;
                Ok(())
            }
            IrStatement::Return(value) => {
                if !self.in_function {
                    return Err(unsupported("Return can only occur in a bytecode function"));
                }
                self.expression(value, 0)?;
                self.emit(Instruction::Return)
            }
            IrStatement::Break => {
                if self.loops.is_empty() {
                    return Err(unsupported("Break is only valid inside a bytecode loop"));
                }
                let at = self.mark();
                self.emit(Instruction::Jump(usize::MAX))?;
                self.loops.last_mut().expect("loop exists").breaks.push(at);
                Ok(())
            }
            IrStatement::Continue => {
                let target = self.loops.last().ok_or_else(|| {
                    unsupported("Continue is only valid inside a bytecode loop")
                })?.continue_target;
                let at = self.mark();
                self.emit(Instruction::Jump(target))?;
                if target == usize::MAX {
                    self.loops.last_mut().expect("loop exists").continues.push(at);
                }
                Ok(())
            }
            _ => Err(unsupported("Bytecode currently supports untyped declarations, integer/boolean expressions, conditionals, while, for-range, break/continue and print")),
        }
    }
}

/// Compile an IR module to a bounded, in-memory integer bytecode prototype.
/// Always verify before executing; this is not a serialized, portable format.
pub fn compile_ir(module: &Module) -> Result<Bytecode, Diagnostic> {
    let mut compiler = Compiler {
        code: Vec::new(),
        scopes: vec![BTreeMap::new()],
        slots: 0,
        loops: Vec::new(),
        function_ids: BTreeMap::new(),
        functions: Vec::new(),
        in_function: false,
    };
    for statement in &module.statements {
        compiler.statement(statement)?;
    }
    compiler.emit(Instruction::Halt)?;
    let bytecode = Bytecode {
        version: BYTECODE_VERSION,
        slots: compiler.slots,
        code: compiler.code,
        functions: compiler.functions,
    };
    verify(&bytecode)?;
    Ok(bytecode)
}

pub fn compile_source(source: &str, language: &str) -> Result<Bytecode, Diagnostic> {
    compile_ir(&lower_source(source, language)?)
}

/// Verify every reachable control-flow path with a fixed-point worklist.
/// Identical stack heights and definitely initialized slots are required at
/// merges, including loop back-edges. This is not yet static type checking.
pub fn verify(program: &Bytecode) -> Result<(), Diagnostic> {
    if program.version != BYTECODE_VERSION {
        return Err(unsupported("Unknown bytecode version"));
    }
    if program.functions.len() > MAX_STACK {
        return Err(diagnostic(4005, "Bytecode function count exceeds limit"));
    }
    for (id, function) in program.functions.iter().enumerate() {
        if function.name.is_empty()
            || function.arity > function.slots
            || function.parameter_types.len() != function.arity
        {
            return Err(unsupported("Invalid bytecode function metadata"));
        }
        verify_unit(
            &function.code,
            function.slots,
            function.arity,
            &program.functions,
            Some(id),
        )?;
    }
    verify_unit(&program.code, program.slots, 0, &program.functions, None)
}

fn verify_unit(
    code: &[Instruction],
    slots: usize,
    params: usize,
    functions: &[CompiledFunction],
    function_id: Option<usize>,
) -> Result<(), Diagnostic> {
    use std::collections::VecDeque;

    if code.is_empty() || code.len() > MAX_INSTRUCTIONS {
        return Err(unsupported(
            "Bytecode instruction count outside verifier limits",
        ));
    }
    if slots > MAX_STACK || params > slots {
        return Err(unsupported("Bytecode slot count outside verifier limits"));
    }
    let last = code.len() - 1;
    match (function_id, &code[last]) {
        (None, Instruction::Halt) | (Some(_), Instruction::Return) => {}
        _ => return Err(unsupported("Bytecode unit has the wrong terminal opcode")),
    }
    for (pc, instruction) in code.iter().enumerate() {
        match instruction {
            Instruction::MakeList(count) if *count > MAX_STACK => {
                return Err(unsupported(
                    "List operand count exceeds bytecode stack limit",
                ));
            }
            Instruction::PushFloat(bits) if !f64::from_bits(*bits).is_finite() => {
                return Err(unsupported("Non-finite bytecode floating-point constant"));
            }
            Instruction::Halt if function_id.is_some() || pc != last => {
                return Err(unsupported(
                    "Halt is only allowed at the end of top-level bytecode",
                ));
            }
            Instruction::Return if function_id.is_none() => {
                return Err(unsupported("Return is only allowed inside a function"));
            }
            Instruction::Jump(target) | Instruction::JumpIfFalse(target)
                if *target >= code.len() =>
            {
                return Err(unsupported(
                    "Bytecode jump destination is outside the program",
                ));
            }
            Instruction::RangeCheck { exit, .. } | Instruction::RangeAdvance { exit, .. }
                if *exit >= code.len() =>
            {
                return Err(unsupported(
                    "Bytecode range jump destination is outside the program",
                ));
            }
            Instruction::Call { function, argc } => {
                let Some(target) = functions.get(*function) else {
                    return Err(unsupported("Call references an invalid function"));
                };
                if target.arity != *argc {
                    return Err(unsupported(
                        "Call argument count differs from function metadata",
                    ));
                }
                if function_id.is_some_and(|current| *function > current) {
                    return Err(unsupported("Forward bytecode calls are unsupported"));
                }
            }
            _ => {}
        }
    }

    #[derive(Clone)]
    struct State {
        depth: usize,
        initialized: Vec<bool>,
    }

    let mut initially_defined = vec![false; slots];
    initially_defined
        .iter_mut()
        .take(params)
        .for_each(|flag| *flag = true);
    let mut states: Vec<Option<State>> = vec![None; code.len()];
    states[0] = Some(State {
        depth: 0,
        initialized: initially_defined,
    });
    let mut pending = VecDeque::from([0usize]);
    let mut reaches_halt = false;

    while let Some(pc) = pending.pop_front() {
        let mut state = states[pc].clone().expect("queued state exists");
        let instruction = &code[pc];
        let mut successors = Vec::with_capacity(2);
        match instruction {
            Instruction::Push(_)
            | Instruction::PushFloat(_)
            | Instruction::PushBool(_)
            | Instruction::PushText(_)
            | Instruction::PushNull => state.depth += 1,
            Instruction::Load(slot) => {
                if !state.initialized.get(*slot).copied().unwrap_or(false) {
                    return Err(unsupported(
                        "Load references a slot not initialized on every path",
                    ));
                }
                state.depth += 1;
            }
            Instruction::Define(slot) => {
                let Some(initialized) = state.initialized.get_mut(*slot) else {
                    return Err(unsupported("Define references an invalid slot"));
                };
                // A declaration in a loop may execute on multiple iterations.
                // Compiler lexical scopes prevent duplicates in the same block.
                *initialized = true;
                state.depth = state
                    .depth
                    .checked_sub(1)
                    .ok_or_else(|| unsupported("Bytecode stack underflow at declaration"))?;
            }
            Instruction::Store(slot) => {
                if !state.initialized.get(*slot).copied().unwrap_or(false) {
                    return Err(unsupported(
                        "Store references a slot not initialized on every path",
                    ));
                }
                state.depth = state
                    .depth
                    .checked_sub(1)
                    .ok_or_else(|| unsupported("Bytecode stack underflow at assignment"))?;
            }
            Instruction::Add
            | Instruction::Sub
            | Instruction::Mul
            | Instruction::FloorDiv
            | Instruction::Div
            | Instruction::Mod
            | Instruction::Index
            | Instruction::Eq
            | Instruction::Ne
            | Instruction::Lt
            | Instruction::Le
            | Instruction::Gt
            | Instruction::Ge => {
                state.depth = state
                    .depth
                    .checked_sub(1)
                    .filter(|depth| *depth > 0)
                    .ok_or_else(|| unsupported("Binary bytecode stack underflow"))?;
            }
            Instruction::MakeList(count) => {
                state.depth = state
                    .depth
                    .checked_sub(*count)
                    .ok_or_else(|| unsupported("List construction stack underflow"))?
                    + 1;
            }
            Instruction::Neg | Instruction::Not | Instruction::TextLen => {
                if state.depth == 0 {
                    return Err(unsupported("Unary bytecode stack underflow"));
                }
            }
            Instruction::Drop => {
                state.depth = state
                    .depth
                    .checked_sub(1)
                    .ok_or_else(|| unsupported("Bytecode drop stack underflow"))?;
            }
            Instruction::Print(count) => {
                state.depth = state
                    .depth
                    .checked_sub(*count)
                    .ok_or_else(|| unsupported("Bytecode print stack underflow"))?;
            }
            Instruction::Call { argc, .. } => {
                state.depth = state.depth.checked_sub(*argc).ok_or_else(|| {
                    unsupported("Bytecode function-call argument stack underflow")
                })? + 1;
            }
            Instruction::Return => {
                if state.depth != 1 {
                    return Err(unsupported(
                        "Bytecode Return requires exactly one result value",
                    ));
                }
                reaches_halt = true;
                continue;
            }
            Instruction::Jump(target) => successors.push(*target),
            Instruction::RangeCheck {
                current,
                stop,
                step,
                exit,
            } => {
                for slot in [current, stop, step] {
                    if !state.initialized.get(*slot).copied().unwrap_or(false) {
                        return Err(unsupported("Range check references an uninitialized slot"));
                    }
                }
                successors.push(*exit);
            }
            Instruction::RangeAdvance {
                current,
                step,
                exit,
            } => {
                for slot in [current, step] {
                    if !state.initialized.get(*slot).copied().unwrap_or(false) {
                        return Err(unsupported(
                            "Range advance references an uninitialized slot",
                        ));
                    }
                }
                successors.push(*exit);
            }
            Instruction::JumpIfFalse(target) => {
                state.depth = state
                    .depth
                    .checked_sub(1)
                    .ok_or_else(|| unsupported("Conditional jump stack underflow"))?;
                successors.push(*target);
            }
            Instruction::Halt => {
                if state.depth != 0 {
                    return Err(unsupported("Bytecode Halt requires an empty stack"));
                }
                reaches_halt = true;
                continue;
            }
        }
        if state.depth > MAX_STACK {
            return Err(diagnostic(4005, "Bytecode operand stack budget exceeded"));
        }
        if !matches!(instruction, Instruction::Jump(_)) {
            successors.push(pc + 1);
        }
        for target in successors {
            if target >= code.len() {
                return Err(unsupported("Bytecode control flow falls beyond final Halt"));
            }
            match states[target].as_mut() {
                None => {
                    states[target] = Some(state.clone());
                    pending.push_back(target);
                }
                Some(previous) => {
                    if previous.depth != state.depth {
                        return Err(unsupported(
                            "Bytecode stack heights disagree at control-flow merge",
                        ));
                    }
                    let mut changed = false;
                    for (old, incoming) in previous.initialized.iter_mut().zip(&state.initialized) {
                        if *old && !incoming {
                            *old = false;
                            changed = true;
                        }
                    }
                    if changed {
                        pending.push_back(target);
                    }
                }
            }
        }
    }
    if !reaches_halt {
        return Err(unsupported(
            "Bytecode has no reachable terminal instruction",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    List(std::rc::Rc<ListValue>),
    Int(i128),
    Float(u64),
    Bool(bool),
    Text(String),
    Null,
}

// Cache expanded size and depth so shared nested lists cannot expand without
// a bound when displayed or compared. Lists remain immutable runtime values.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListValue {
    items: Vec<Value>,
    nodes: usize,
    bytes: usize,
    depth: usize,
}

fn make_list(items: Vec<Value>) -> Result<Value, Diagnostic> {
    let mut nodes = 1_usize;
    let mut bytes = 2_usize;
    let mut depth = 1_usize;
    for item in &items {
        let (n, b, d) = match item {
            Value::List(list) => (list.nodes, list.bytes, list.depth),
            Value::Text(text) => (1, text.len(), 0),
            other => (1, other.display().len(), 0),
        };
        nodes = nodes.saturating_add(n);
        bytes = bytes.saturating_add(b).saturating_add(2);
        depth = depth.max(d + 1);
    }
    if nodes > MAX_INSTRUCTIONS || bytes > MAX_OUTPUT || depth > MAX_EXPR_DEPTH {
        return Err(diagnostic(
            4005,
            "Bytecode list exceeds size or nesting budget",
        ));
    }
    Ok(Value::List(std::rc::Rc::new(ListValue {
        items,
        nodes,
        bytes,
        depth,
    })))
}

fn concat_lists(a: &ListValue, b: &ListValue) -> Result<Value, Diagnostic> {
    // Check expanded size before cloning text or nested list handles.
    if a.nodes.saturating_add(b.nodes) > MAX_INSTRUCTIONS + 1
        || a.bytes.saturating_add(b.bytes) > MAX_OUTPUT + 2
    {
        return Err(diagnostic(
            4005,
            "Bytecode list concatenation exceeds budget",
        ));
    }
    let mut items = Vec::with_capacity(a.items.len() + b.items.len());
    items.extend(a.items.iter().cloned());
    items.extend(b.items.iter().cloned());
    make_list(items)
}

fn repeat_list(list: &ListValue, count: i128) -> Result<Value, Diagnostic> {
    if count <= 0 || list.items.is_empty() {
        return make_list(Vec::new());
    }
    let count = usize::try_from(count)
        .ok()
        .filter(|n| {
            (list.nodes - 1).saturating_mul(*n) < MAX_INSTRUCTIONS
                && (list.bytes - 2).saturating_mul(*n) <= MAX_OUTPUT - 2
        })
        .ok_or_else(|| diagnostic(4005, "Bytecode list repetition exceeds budget"))?;
    let mut items = Vec::with_capacity(list.items.len() * count);
    for _ in 0..count {
        items.extend(list.items.iter().cloned());
    }
    make_list(items)
}

fn sequence_index(index: i128, len: usize) -> Result<usize, Diagnostic> {
    let index = if index < 0 {
        index + len as i128
    } else {
        index
    };
    usize::try_from(index)
        .ok()
        .filter(|i| *i < len)
        .ok_or_else(|| unsupported("Index outside sequence bounds"))
}

impl Value {
    fn matches_type(&self, expected: ValueType) -> bool {
        matches!(
            (self, expected),
            (Self::Int(_), ValueType::Int)
                | (Self::Float(_), ValueType::Float)
                | (Self::Bool(_), ValueType::Bool)
                | (Self::Text(_), ValueType::Str)
        )
    }

    fn display(&self) -> String {
        match self {
            Value::List(list) => format!(
                "[{}]",
                list.items
                    .iter()
                    .map(Value::display)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Int(value) => value.to_string(),
            Value::Float(bits) => crate::evaluator::RuntimeValue::Float(*bits).display(),
            Value::Bool(value) => value.to_string(),
            Value::Text(value) => value.clone(),
            Value::Null => "null".to_owned(),
        }
    }
}

fn numeric_value(value: &Value) -> Option<crate::evaluator::RuntimeValue> {
    use crate::evaluator::RuntimeValue;
    match value {
        Value::Int(n) => Some(RuntimeValue::Int(*n)),
        Value::Float(bits) => Some(RuntimeValue::Float(*bits)),
        _ => None,
    }
}

fn numeric_order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    crate::evaluator::numeric_cmp(&numeric_value(a)?, &numeric_value(b)?)
}

fn values_equal(a: &Value, b: &Value) -> bool {
    if let Some(order) = numeric_order(a, b) {
        return order.is_eq();
    }
    match (a, b) {
        (Value::List(a), Value::List(b)) => {
            std::rc::Rc::ptr_eq(a, b)
                || (a.items.len() == b.items.len()
                    && a.items
                        .iter()
                        .zip(&b.items)
                        .all(|(x, y)| values_equal(x, y)))
        }
        _ => a == b,
    }
}

fn values_order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let Some(order) = numeric_order(a, b) {
        return Some(order);
    }
    match (a, b) {
        (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
        (Value::List(a), Value::List(b)) => {
            if std::rc::Rc::ptr_eq(a, b) {
                return Some(std::cmp::Ordering::Equal);
            }
            for (x, y) in a.items.iter().zip(&b.items) {
                if !values_equal(x, y) {
                    return values_order(x, y);
                }
            }
            Some(a.items.len().cmp(&b.items.len()))
        }
        _ => None,
    }
}

fn as_float(value: &Value) -> Option<f64> {
    match value {
        Value::Int(n) => Some(*n as f64),
        Value::Float(bits) => Some(f64::from_bits(*bits)),
        _ => None,
    }
}

fn finite_float(value: f64) -> Result<Value, Diagnostic> {
    if !value.is_finite() {
        return Err(diagnostic(4003, "Non-finite floating-point result"));
    }
    Ok(Value::Float(value.to_bits()))
}

fn float_binary(a: &Value, b: &Value, op: &Instruction) -> Result<Value, Diagnostic> {
    let (Some(a), Some(b)) = (as_float(a), as_float(b)) else {
        return Err(unsupported("Numeric operation requires numbers"));
    };
    if b == 0.0
        && matches!(
            op,
            Instruction::Div | Instruction::FloorDiv | Instruction::Mod
        )
    {
        return Err(diagnostic(4002, "Division by zero at runtime"));
    }
    let value = match op {
        Instruction::Add => a + b,
        Instruction::Sub => a - b,
        Instruction::Mul => a * b,
        Instruction::Div => a / b,
        Instruction::FloorDiv => (a / b).floor(),
        Instruction::Mod => {
            let r = a % b;
            if r != 0.0 && r.is_sign_negative() != b.is_sign_negative() {
                r + b
            } else {
                r
            }
        }
        _ => return Err(unsupported("Invalid floating-point instruction")),
    };
    finite_float(value)
}

struct CallFrame {
    pc: usize,
    function_id: Option<usize>,
    variables: Vec<Option<Value>>,
    stack: Vec<Value>,
}

/// Execute verified instructions with an explicit PC and step budget.
/// Bytecode can jump backwards, but never bypass its software instruction
/// budget. This is not an OS-enforced sandbox for untrusted source.
pub fn execute(program: &Bytecode) -> Result<String, Diagnostic> {
    verify(program)?;
    let mut variables = vec![None::<Value>; program.slots];
    let mut stack = Vec::<Value>::new();
    let mut output = String::new();
    let mut pc = 0usize;
    let mut steps = 0usize;
    let mut current_function: Option<usize> = None;
    let mut frames: Vec<CallFrame> = Vec::new();
    loop {
        steps += 1;
        if steps > MAX_INSTRUCTIONS {
            return Err(diagnostic(4005, "Bytecode VM instruction budget exhausted"));
        }
        let code = match current_function {
            Some(id) => &program.functions[id].code,
            None => &program.code,
        };
        let instruction = &code[pc];
        match instruction {
            Instruction::Push(value) => stack.push(Value::Int(*value)),
            Instruction::PushFloat(bits) => stack.push(Value::Float(*bits)),
            Instruction::PushBool(value) => stack.push(Value::Bool(*value)),
            Instruction::PushText(value) => stack.push(Value::Text(value.clone())),
            Instruction::PushNull => stack.push(Value::Null),
            Instruction::Load(slot) => {
                let value = variables[*slot]
                    .clone()
                    .ok_or_else(|| unsupported("Uninitialized bytecode slot at runtime"))?;
                stack.push(value);
            }
            Instruction::Define(slot) | Instruction::Store(slot) => {
                variables[*slot] = stack.pop();
            }
            Instruction::Add | Instruction::Sub | Instruction::Mul => {
                let right = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                let left = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                match (left, right, instruction) {
                    (Value::Text(a), Value::Text(b), Instruction::Add) => {
                        if a.len().saturating_add(b.len()) > MAX_OUTPUT {
                            return Err(diagnostic(
                                4005,
                                "Bytecode text concatenation exceeds 1 MiB",
                            ));
                        }
                        stack.push(Value::Text(a + &b));
                    }
                    (Value::Text(text), Value::Int(count), Instruction::Mul)
                    | (Value::Int(count), Value::Text(text), Instruction::Mul) => {
                        if count <= 0 || text.is_empty() {
                            stack.push(Value::Text(String::new()));
                        } else {
                            let count = usize::try_from(count)
                                .ok()
                                .filter(|n| text.len().saturating_mul(*n) <= MAX_OUTPUT)
                                .ok_or_else(|| {
                                    diagnostic(4005, "Bytecode text repetition exceeds 1 MiB")
                                })?;
                            stack.push(Value::Text(text.repeat(count)));
                        }
                    }
                    (Value::List(a), Value::List(b), Instruction::Add) => {
                        stack.push(concat_lists(&a, &b)?);
                    }
                    (Value::List(list), Value::Int(count), Instruction::Mul)
                    | (Value::Int(count), Value::List(list), Instruction::Mul) => {
                        stack.push(repeat_list(&list, count)?);
                    }
                    (Value::Int(a), Value::Int(b), op) => {
                        let result = match op {
                            Instruction::Add => a.checked_add(b),
                            Instruction::Sub => a.checked_sub(b),
                            _ => a.checked_mul(b),
                        }
                        .ok_or_else(|| diagnostic(4003, "Bytecode arithmetic overflow"))?;
                        stack.push(Value::Int(result));
                    }
                    (a, b, op) => stack.push(float_binary(&a, &b, op)?),
                }
            }
            Instruction::FloorDiv | Instruction::Mod | Instruction::Div => {
                let b = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                let a = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                if let (Value::Int(a), Value::Int(b)) = (&a, &b) {
                    if !matches!(instruction, Instruction::Div) {
                        if *b == 0 {
                            return Err(diagnostic(4002, "Division by zero at runtime"));
                        }
                        let (q, r) = crate::evaluator::floor_div_rem(*a, *b)
                            .ok_or_else(|| diagnostic(4003, "Bytecode division overflow"))?;
                        let value = if matches!(instruction, Instruction::FloorDiv) {
                            q
                        } else {
                            r
                        };
                        stack.push(Value::Int(value));
                    } else {
                        stack.push(float_binary(&Value::Int(*a), &Value::Int(*b), instruction)?);
                    }
                } else {
                    stack.push(float_binary(&a, &b, instruction)?);
                }
            }
            Instruction::Neg => {
                let value = match stack.pop() {
                    Some(Value::Int(n)) => Value::Int(
                        n.checked_neg()
                            .ok_or_else(|| diagnostic(4003, "Bytecode unary negation overflow"))?,
                    ),
                    Some(Value::Float(bits)) => finite_float(-f64::from_bits(bits))?,
                    _ => return Err(unsupported("Unary minus requires a number")),
                };
                stack.push(value);
            }
            Instruction::MakeList(count) => {
                let start = stack.len() - *count;
                let items = stack.split_off(start);
                stack.push(make_list(items)?);
            }
            Instruction::Index => {
                let Some(Value::Int(index)) = stack.pop() else {
                    return Err(unsupported("Index must be an integer"));
                };
                let value = match stack.pop() {
                    Some(Value::List(list)) => {
                        list.items[sequence_index(index, list.items.len())?].clone()
                    }
                    Some(Value::Text(text)) => {
                        let i = sequence_index(index, text.chars().count())?;
                        Value::Text(text.chars().nth(i).expect("validated index").to_string())
                    }
                    _ => return Err(unsupported("Indexing requires a list or text")),
                };
                stack.push(value);
            }
            Instruction::TextLen => {
                let len = match stack.pop() {
                    Some(Value::Text(text)) => text.chars().count(),
                    Some(Value::List(list)) => list.items.len(),
                    _ => return Err(unsupported("Bytecode len requires a list or text")),
                };
                stack.push(Value::Int(len as i128));
            }
            Instruction::Not => {
                let Some(Value::Bool(value)) = stack.pop() else {
                    return Err(unsupported("Logical not requires a boolean"));
                };
                stack.push(Value::Bool(!value));
            }
            Instruction::Eq | Instruction::Ne => {
                let right = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                let left = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                let equal = values_equal(&left, &right);
                stack.push(Value::Bool(if matches!(instruction, Instruction::Eq) {
                    equal
                } else {
                    !equal
                }));
            }
            Instruction::Lt | Instruction::Le | Instruction::Gt | Instruction::Ge => {
                let right = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                let left = stack
                    .pop()
                    .ok_or_else(|| unsupported("VM stack underflow"))?;
                let order = values_order(&left, &right)
                    .ok_or_else(|| unsupported("Values cannot be ordered"))?;
                let value = match instruction {
                    Instruction::Lt => order.is_lt(),
                    Instruction::Le => !order.is_gt(),
                    Instruction::Gt => order.is_gt(),
                    _ => !order.is_lt(),
                };
                stack.push(Value::Bool(value));
            }
            Instruction::RangeCheck {
                current,
                stop,
                step,
                exit,
            } => {
                let (Some(Value::Int(current)), Some(Value::Int(stop)), Some(Value::Int(step))) =
                    (&variables[*current], &variables[*stop], &variables[*step])
                else {
                    return Err(unsupported("range arguments must be integers"));
                };
                if *step == 0 {
                    return Err(diagnostic(4006, "range step cannot be zero"));
                }
                let in_range = if *step > 0 {
                    current < stop
                } else {
                    current > stop
                };
                if !in_range {
                    pc = *exit;
                    continue;
                }
            }
            Instruction::RangeAdvance {
                current,
                step,
                exit,
            } => {
                let (Some(Value::Int(value)), Some(Value::Int(step))) =
                    (&variables[*current], &variables[*step])
                else {
                    return Err(unsupported("range current value and step must be integers"));
                };
                if let Some(next) = value.checked_add(*step) {
                    variables[*current] = Some(Value::Int(next));
                } else {
                    // The reference evaluator terminates rather than wrapping
                    // when the final iteration crosses the i128 boundary.
                    pc = *exit;
                    continue;
                }
            }
            Instruction::Jump(target) => {
                pc = *target;
                continue;
            }
            Instruction::JumpIfFalse(target) => {
                let Some(Value::Bool(condition)) = stack.pop() else {
                    return Err(unsupported("While and if conditions must be boolean"));
                };
                if !condition {
                    pc = *target;
                    continue;
                }
            }
            Instruction::Drop => {
                stack.pop();
            }
            Instruction::Print(count) => {
                let start = stack.len() - *count;
                for (i, value) in stack[start..].iter().enumerate() {
                    let rendered = value.display();
                    if output
                        .len()
                        .saturating_add(rendered.len())
                        .saturating_add(1)
                        > MAX_OUTPUT
                    {
                        return Err(diagnostic(4005, "Bytecode output budget exceeded"));
                    }
                    if i != 0 {
                        output.push(' ');
                    }
                    output.push_str(&rendered);
                }
                if output.len() >= MAX_OUTPUT {
                    return Err(diagnostic(4005, "Bytecode output budget exceeded"));
                }
                output.push('\n');
                stack.truncate(start);
            }
            Instruction::Call { function, argc } => {
                if frames.len() >= 32 {
                    return Err(diagnostic(4005, "Bytecode function call depth exceeded"));
                }
                let target = &program.functions[*function];
                let start = stack.len() - *argc;
                // Validate before consuming the caller's operands or pushing
                // a new frame. No implicit conversions or truthiness.
                for (index, (argument, annotation)) in stack[start..]
                    .iter()
                    .zip(&target.parameter_types)
                    .enumerate()
                {
                    if annotation.is_some_and(|expected| !argument.matches_type(expected)) {
                        return Err(unsupported(format!(
                            "Function {:?} argument {} violates its bytecode type annotation",
                            target.name,
                            index + 1
                        )));
                    }
                }
                let arguments = stack.split_off(start);
                frames.push(CallFrame {
                    pc: pc + 1,
                    function_id: current_function,
                    variables,
                    stack,
                });
                variables = vec![None; target.slots];
                for (slot, value) in arguments.into_iter().enumerate() {
                    variables[slot] = Some(value);
                }
                stack = Vec::new();
                current_function = Some(*function);
                pc = 0;
                continue;
            }
            Instruction::Return => {
                let value = stack
                    .pop()
                    .ok_or_else(|| unsupported("Empty function return stack"))?;
                let function_id =
                    current_function.ok_or_else(|| unsupported("Return without function"))?;
                let function = &program.functions[function_id];
                if function
                    .return_type
                    .is_some_and(|expected| !value.matches_type(expected))
                {
                    return Err(unsupported(format!(
                        "Function {:?} returned a value incompatible with its bytecode return annotation",
                        function.name
                    )));
                }
                let saved = frames
                    .pop()
                    .ok_or_else(|| unsupported("Return without caller"))?;
                variables = saved.variables;
                stack = saved.stack;
                stack.push(value);
                current_function = saved.function_id;
                pc = saved.pc;
                continue;
            }
            Instruction::Halt => return Ok(output),
        }
        pc += 1;
    }
}

pub fn execute_source(source: &str, language: &str) -> Result<String, Diagnostic> {
    execute(&compile_source(source, language)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_folding_emits_one_push_without_changing_runtime_results() {
        for (profile, source) in [
            (
                "ai",
                "let value = (2 + 3) * (7 - 4)\nprint(value, -((8 + 1) * 2))",
            ),
            (
                "sk",
                "nech value = (2 + 3) * (7 - 4)\nvypis(value, -((8 + 1) * 2))",
            ),
            (
                "en",
                "let value = (2 + 3) * (7 - 4)\nprint(value, -((8 + 1) * 2))",
            ),
        ] {
            let compiled = compile_source(source, profile).unwrap();
            assert!(compiled.code.contains(&Instruction::Push(15)));
            assert!(compiled.code.contains(&Instruction::Push(-18)));
            assert!(!compiled.code.contains(&Instruction::Add));
            assert!(!compiled.code.contains(&Instruction::Sub));
            assert!(!compiled.code.contains(&Instruction::Mul));
            assert_eq!(
                execute(&compiled).unwrap(),
                crate::evaluate_source(source, profile).unwrap()
            );
            let encoded = crate::bytecode_format::encode(&compiled).unwrap();
            let loaded = crate::bytecode_format::decode(&encoded).unwrap();
            assert_eq!(
                execute(&loaded).unwrap(),
                crate::evaluate_source(source, profile).unwrap()
            );
            assert_eq!(u16::from_le_bytes([encoded[8], encoded[9]]), 2);
        }
    }

    #[test]
    fn folding_never_masks_i128_overflow_or_proof_of_runtime_error() {
        let overflow = "print(170141183460469231731687303715884105727 + 1 - 1)";
        assert_eq!(
            execute_source(overflow, "ai").unwrap_err().code,
            crate::evaluate_source(overflow, "ai").unwrap_err().code
        );
        let compiled = compile_source(overflow, "ai").unwrap();
        assert!(compiled.code.contains(&Instruction::Add));
        assert!(compiled.code.contains(&Instruction::Sub));
        let mixed = "let x = 4\nprint(x * (3 + 5))";
        let bytecode = compile_source(mixed, "ai").unwrap();
        assert!(bytecode.code.contains(&Instruction::Mul));
        assert!(bytecode.code.contains(&Instruction::Push(8)));
        assert_eq!(
            execute(&bytecode).unwrap(),
            crate::evaluate_source(mixed, "ai").unwrap()
        );
    }

    #[test]
    fn bytecode_matches_interpreter_on_ai_and_slovak() {
        for (language, source) in [
            (
                "ai",
                "let a = 4\nlet b = 5\nprint(a + b)\na = a * 2\nprint(a)",
            ),
            (
                "sk",
                "nech a = 4\nnech b = 5\nvypis(a + b)\na = a * 2\nvypis(a)",
            ),
        ] {
            let output = execute_source(source, language).unwrap();
            assert_eq!(output, "9\n8\n");
            assert_eq!(output, crate::evaluate_source(source, language).unwrap());
        }
    }

    #[test]
    fn verifier_rejects_invalid_stack_and_slots() {
        let bad = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![Instruction::Add, Instruction::Halt],
        };
        assert_eq!(verify(&bad).unwrap_err().code, 4004);
        let bad = Bytecode {
            version: BYTECODE_VERSION,
            slots: 1,
            functions: Vec::new(),
            code: vec![Instruction::Load(0), Instruction::Drop, Instruction::Halt],
        };
        assert_eq!(verify(&bad).unwrap_err().code, 4004);
        let bad = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![Instruction::Halt, Instruction::Push(3)],
        };
        assert_eq!(verify(&bad).unwrap_err().code, 4004);
    }

    #[test]
    fn typed_function_signatures_enforce_integer_and_boolean_values() {
        let valid = "fn identity(flag: bool): bool { return flag }\nfn twice(n: int): int { return n * 2 }\nprint(identity(true))\nprint(twice(5))";
        let compiled = compile_source(valid, "ai").unwrap();
        assert_eq!(
            compiled.functions[0].parameter_types,
            vec![Some(ValueType::Bool)]
        );
        assert_eq!(compiled.functions[0].return_type, Some(ValueType::Bool));
        assert_eq!(
            compiled.functions[1].parameter_types,
            vec![Some(ValueType::Int)]
        );
        assert_eq!(execute(&compiled).unwrap(), "true\n10\n");
        assert_eq!(
            execute(&compiled).unwrap(),
            crate::evaluate_source(valid, "ai").unwrap()
        );
        let untyped = "fn identity(flag) { return flag }\nprint(identity(true))";
        assert_eq!(
            compile_source(untyped, "ai").unwrap().functions[0].parameter_types,
            vec![None]
        );
    }

    #[test]
    fn bytecode_typed_calls_reject_invalid_arguments_and_returns() {
        for source in [
            "fn f(flag: bool): bool { return flag }\nprint(f(4))",
            "fn f(n: int): bool { return n }\nprint(f(4))",
            "fn f(n: int): bool { print(n) }\nprint(f(4))",
        ] {
            assert_eq!(execute_source(source, "ai").unwrap_err().code, 4004);
            assert_eq!(crate::evaluate_source(source, "ai").unwrap_err().code, 4004);
        }
        assert_eq!(
            execute_source("fn f(n: float): int { return 1 }\nprint(f(2))", "ai")
                .unwrap_err()
                .code,
            4004
        );
    }

    #[test]
    fn bytecode_unicode_scalar_len_matches_reference_runtime() {
        for (profile, source) in [
            ("ai", "fn chars(s: str): int { return len(s) }\nprint(chars(\"Život ☸\"), len(\"\"), len(\"👩‍💻\"), len(\"ž\" + \"a\"))"),
            ("sk", "funkcia chars(s: text): cele { vrat dlzka(s) }\nvypis(chars(\"Život ☸\"), dlzka(\"\"), dlzka(\"👩‍💻\"), dlzka(\"ž\" + \"a\"))"),
            ("en", "function chars(s: str): int { return len(s) }\nprint(chars(\"Život ☸\"), len(\"\"), len(\"👩‍💻\"), len(\"ž\" + \"a\"))"),
        ] {
            let vm = execute_source(source, profile).unwrap();
            assert_eq!(vm, "7 0 3 2\n");
            assert_eq!(vm, crate::evaluate_source(source, profile).unwrap());
            let compiled = compile_source(source, profile).unwrap();
            assert!(compiled.functions.iter().any(|f| f.code.contains(&Instruction::TextLen)));
        }
    }

    #[test]
    fn bytecode_len_rejects_arity_type_and_stack_underflow() {
        for source in ["print(len())", "print(len(\"a\", \"b\"))"] {
            assert_eq!(compile_source(source, "ai").unwrap_err().code, 4007);
        }
        assert_eq!(
            execute_source("print(len(42))", "ai").unwrap_err().code,
            4004
        );
        let invalid = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![Instruction::TextLen, Instruction::Halt],
        };
        assert_eq!(verify(&invalid).unwrap_err().code, 4004);
    }

    #[test]
    fn strings_and_typed_string_functions_match_rust_ast_evaluator() {
        for (profile, source) in [
            ("ai", "let a = \"Život\"\nlet b = a + \" ☸\"\nprint(a, b, b == \"Život ☸\", a != b)\nfn identity(s: str): str { return s }\nprint(identity(b))"),
            ("sk", "nech a = \"Život\"\nnech b = a + \" ☸\"\nvypis(a, b, b == \"Život ☸\", a != b)\nfunkcia identity(s: text): text { vrat s }\nvypis(identity(b))"),
            ("en", "let a = \"Život\"\nlet b = a + \" ☸\"\nprint(a, b, b == \"Život ☸\", a != b)\nfunction identity(s: str): str { return s }\nprint(identity(b))"),
        ] {
            let actual = execute_source(source, profile).unwrap();
            assert_eq!(actual, crate::evaluate_source(source, profile).unwrap());
        }
    }

    #[test]
    fn string_operations_have_bounded_runtime_behavior() {
        let source = "let text = \"x\"\nfor i in range(22) { text = text + text }\nprint(text)";
        assert_eq!(execute_source(source, "ai").unwrap_err().code, 4005);
        assert_eq!(
            execute_source("print(\"a\" - \"b\")", "ai")
                .unwrap_err()
                .code,
            4004
        );
    }

    #[test]
    fn signed_range_loops_match_the_reference_evaluator() {
        for (profile, source) in [
            ("ai", include_str!("../examples/bytecode_for_ai.nbd")),
            ("sk", include_str!("../examples/bytecode_for_sk.nbd")),
            ("en", include_str!("../examples/bytecode_for_en.nbd")),
            ("ai", include_str!("../examples/bytecode_for_nested_ai.nbd")),
            ("ai", include_str!("../examples/bytecode_for_shadow_ai.nbd")),
            (
                "ai",
                include_str!("../examples/bytecode_for_overflow_ai.nbd"),
            ),
        ] {
            let vm = execute_source(source, profile).unwrap();
            let reference = crate::evaluate_source(source, profile).unwrap();
            assert_eq!(vm, reference, "{profile}: {source}");
        }
    }

    #[test]
    fn range_step_zero_has_the_reference_error_number() {
        let source = include_str!("../examples/bytecode_for_bad_step_ai.nbd");
        assert_eq!(execute_source(source, "ai").unwrap_err().code, 4006);
        assert_eq!(crate::evaluate_source(source, "ai").unwrap_err().code, 4006);
    }

    #[test]
    fn malicious_range_slots_and_jump_targets_fail_verification() {
        let bad = Bytecode {
            version: BYTECODE_VERSION,
            slots: 3,
            functions: Vec::new(),
            code: vec![
                Instruction::RangeCheck {
                    current: 0,
                    stop: 1,
                    step: 2,
                    exit: 1,
                },
                Instruction::Halt,
            ],
        };
        assert_eq!(verify(&bad).unwrap_err().code, 4004);
        let bad = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![
                Instruction::RangeAdvance {
                    current: 0,
                    step: 0,
                    exit: 4,
                },
                Instruction::Halt,
            ],
        };
        assert_eq!(verify(&bad).unwrap_err().code, 4004);
    }

    #[test]
    fn integer_overflow_is_reported_not_wrapped() {
        let program = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![
                Instruction::Push(i128::MAX),
                Instruction::Push(1),
                Instruction::Add,
                Instruction::Drop,
                Instruction::Halt,
            ],
        };
        assert_eq!(execute(&program).unwrap_err().code, 4003);
    }

    #[test]
    fn localized_unicode_names_compile() {
        let source = "nech číslo = 12\nvypis(číslo - 5)";
        assert_eq!(execute_source(source, "sk").unwrap(), "7\n");
    }

    #[test]
    fn if_while_break_continue_match_existing_runtime() {
        let source = "let i = 0
let total = 0
while i < 5 {
  i = i + 1
  if i == 2 { continue }
  if i == 5 { break }
  total = total + i
}
print(total)
if total >= 8 { print(true) } else { print(false) }";
        let bytecode_output = execute_source(source, "ai").unwrap();
        assert_eq!(bytecode_output, "8\ntrue\n");
        assert_eq!(
            bytecode_output,
            crate::evaluate_source(source, "ai").unwrap()
        );
    }

    #[test]
    fn branch_and_loop_scopes_can_shadow_variables() {
        let source = "let x = 4
if true { let x = 9 print(x) }
print(x)
while x < 7 {
  let temporary = x + 1
  x = temporary
  print(x)
}";
        let bytecode_output = execute_source(source, "ai").unwrap();
        assert_eq!(bytecode_output, "9\n4\n5\n6\n7\n");
        assert_eq!(
            bytecode_output,
            crate::evaluate_source(source, "ai").unwrap()
        );
    }

    #[test]
    fn malformed_jumps_and_uninitialized_branches_are_rejected() {
        let outside = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![Instruction::Jump(9), Instruction::Halt],
        };
        assert_eq!(verify(&outside).unwrap_err().code, 4004);
        let uninitialized = Bytecode {
            version: BYTECODE_VERSION,
            slots: 1,
            functions: Vec::new(),
            code: vec![
                Instruction::PushBool(false),
                Instruction::JumpIfFalse(4),
                Instruction::Push(1),
                Instruction::Define(0),
                Instruction::Load(0),
                Instruction::Drop,
                Instruction::Halt,
            ],
        };
        assert_eq!(verify(&uninitialized).unwrap_err().code, 4004);
        let mismatched = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![
                Instruction::PushBool(true),
                Instruction::JumpIfFalse(3),
                Instruction::Push(5),
                Instruction::Halt,
            ],
        };
        assert_eq!(verify(&mismatched).unwrap_err().code, 4004);
    }

    #[test]
    fn infinite_empty_while_stops_at_step_budget() {
        let error = execute_source("while true { }", "ai").unwrap_err();
        assert_eq!(error.code, 4005);
    }

    #[test]
    fn non_boolean_conditions_fail_without_truthiness() {
        let error = execute_source("if 1 { print(2) }", "ai").unwrap_err();
        assert_eq!(error.code, 4004);
    }

    #[test]
    fn named_functions_match_tree_evaluator_for_ai_sk_en() {
        for (profile, source) in [
            ("ai", include_str!("../examples/bytecode_functions_ai.nbd")),
            ("sk", include_str!("../examples/bytecode_functions_sk.nbd")),
            ("en", include_str!("../examples/bytecode_functions_en.nbd")),
            (
                "ai",
                include_str!("../examples/bytecode_function_control_ai.nbd"),
            ),
            (
                "ai",
                include_str!("../examples/bytecode_function_null_ai.nbd"),
            ),
        ] {
            let compiled = compile_source(source, profile).unwrap();
            assert!(!compiled.functions.is_empty());
            let output = execute(&compiled).unwrap();
            assert_eq!(output, crate::evaluate_source(source, profile).unwrap());
        }
    }

    #[test]
    fn wrong_arity_and_unbounded_recursion_are_numbered() {
        let arity = include_str!("../examples/bytecode_function_bad_arity_ai.nbd");
        assert_eq!(compile_source(arity, "ai").unwrap_err().code, 4007);
        let recursive = include_str!("../examples/bytecode_function_recursive_ai.nbd");
        let compiled = compile_source(recursive, "ai").unwrap();
        assert_eq!(execute(&compiled).unwrap_err().code, 4005);
    }

    #[test]
    fn recursive_factorial_runs_in_rust_bytecode() {
        let source = "fn factorial(n: int): int {
  if n <= 1 { return 1 }
  return n * factorial(n - 1)
}
print(factorial(5))";
        let compiled = compile_source(source, "ai").unwrap();
        assert_eq!(execute(&compiled).unwrap(), "120\n");
        let encoded = crate::bytecode_format::encode(&compiled).unwrap();
        let decoded = crate::bytecode_format::decode(&encoded).unwrap();
        assert_eq!(execute(&decoded).unwrap(), "120\n");
    }

    #[test]
    fn globals_and_closures_are_not_silently_supported() {
        let globals = include_str!("../examples/bytecode_function_globals_ai.nbd");
        assert_eq!(compile_source(globals, "ai").unwrap_err().code, 4001);
        let nested = "fn outer(x) { fn inner(y) { return y + 1 } return x }";
        assert_eq!(compile_source(nested, "ai").unwrap_err().code, 4004);
    }

    #[test]
    fn verifier_rejects_invalid_function_calls_and_returns() {
        let function = CompiledFunction {
            name: "identity".to_owned(),
            arity: 1,
            slots: 1,
            parameter_types: vec![Some(ValueType::Bool)],
            return_type: Some(ValueType::Bool),
            code: vec![Instruction::Load(0), Instruction::Return],
        };
        let make = |code| Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            code,
            functions: vec![function.clone()],
        };
        let missing_arg = make(vec![
            Instruction::Call {
                function: 0,
                argc: 1,
            },
            Instruction::Drop,
            Instruction::Halt,
        ]);
        assert_eq!(verify(&missing_arg).unwrap_err().code, 4004);
        let mut wrong_metadata = make(vec![Instruction::Halt]);
        wrong_metadata.functions[0].parameter_types.clear();
        assert_eq!(verify(&wrong_metadata).unwrap_err().code, 4004);
        let bad_id = make(vec![
            Instruction::Call {
                function: 1,
                argc: 0,
            },
            Instruction::Drop,
            Instruction::Halt,
        ]);
        assert_eq!(verify(&bad_id).unwrap_err().code, 4004);
        let bad_return = make(vec![Instruction::Return, Instruction::Halt]);
        assert_eq!(verify(&bad_return).unwrap_err().code, 4004);
        let cyclic_function = CompiledFunction {
            code: vec![
                Instruction::Load(0),
                Instruction::Call {
                    function: 0,
                    argc: 1,
                },
                Instruction::Return,
            ],
            ..function
        };
        let cyclic = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            code: vec![
                Instruction::PushBool(true),
                Instruction::Call {
                    function: 0,
                    argc: 1,
                },
                Instruction::Drop,
                Instruction::Halt,
            ],
            functions: vec![cyclic_function],
        };
        verify(&cyclic).unwrap();
        assert_eq!(execute(&cyclic).unwrap_err().code, 4005);
    }

    #[test]
    fn verifier_rejects_output_stack_underflow() {
        let program = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![Instruction::Print(1), Instruction::Halt],
        };
        assert!(verify(&program).is_err());
    }
}

#[cfg(test)]
mod text_order_tests {
    use super::*;

    #[test]
    fn text_order_matches_evaluator_and_serialized_bytecode() {
        let source = "print(\"a\" < \"b\", \"z\" >= \"z\", \"ž\" > \"a\")";
        let program = compile_source(source, "ai").unwrap();
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "true true true\n");
        assert_eq!(execute(&program).unwrap(), expected);
        let encoded = crate::bytecode_format::encode(&program).unwrap();
        let decoded = crate::bytecode_format::decode(&encoded).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn mixed_text_and_integer_order_is_rejected() {
        assert_eq!(
            execute_source("print(1 < \"a\")", "ai").unwrap_err().code,
            4004
        );
    }
}

#[cfg(test)]
mod text_repeat_tests {
    use super::*;

    #[test]
    fn text_repetition_matches_evaluator_and_roundtrip() {
        let source = "print(\"ž\" * 3, 2 * \"a\", len(\"x\" * -1), len(0 * \"x\"))";
        let program = compile_source(source, "ai").unwrap();
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "žžž aa 0 0\n");
        assert_eq!(execute(&program).unwrap(), expected);
        let encoded = crate::bytecode_format::encode(&program).unwrap();
        let decoded = crate::bytecode_format::decode(&encoded).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn oversized_text_repetition_is_rejected() {
        assert_eq!(
            execute_source("print(\"x\" * 1048577)", "ai")
                .unwrap_err()
                .code,
            4005
        );
    }
}

#[cfg(test)]
mod short_circuit_tests {
    use super::*;

    #[test]
    fn boolean_operators_match_evaluator_and_roundtrip() {
        let source = "print(true and false, false or true, true or false, false and true)";
        let program = compile_source(source, "ai").unwrap();
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "false true true false\n");
        assert_eq!(execute(&program).unwrap(), expected);
        let encoded = crate::bytecode_format::encode(&program).unwrap();
        let decoded = crate::bytecode_format::decode(&encoded).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn short_circuit_skips_side_effects_and_errors() {
        let source =
            "fn noisy() { print(99) return true }\nprint(false and noisy(), true or noisy())";
        assert_eq!(execute_source(source, "ai").unwrap(), "false true\n");
        assert_eq!(
            execute_source("print(false and 1, true or 1)", "ai").unwrap(),
            "false true\n"
        );
    }

    #[test]
    fn evaluated_operands_must_be_boolean() {
        for source in ["true and 1", "false or 1", "1 and true", "1 or false"] {
            assert_eq!(execute_source(source, "ai").unwrap_err().code, 4004);
        }
    }
}

#[cfg(test)]
mod integer_division_tests {
    use super::*;

    #[test]
    fn signed_division_roundtrips_with_text() {
        let source = "print(\"q\", -7 // 3, 7 // -3, -7 % 3, 7 % -3)";
        let compiled = compile_source(source, "ai").unwrap();
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "q -3 -3 2 -2\n");
        assert_eq!(execute(&compiled).unwrap(), expected);
        let wire = crate::bytecode_format::encode(&compiled).unwrap();
        assert_eq!(u16::from_le_bytes([wire[8], wire[9]]), 4);
        let decoded = crate::bytecode_format::decode(&wire).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn division_by_zero_is_numbered() {
        for source in ["7 // 0", "7 % 0"] {
            assert_eq!(execute_source(source, "ai").unwrap_err().code, 4002);
        }
    }

    #[test]
    fn division_opcodes_require_two_stack_operands() {
        for op in [Instruction::FloorDiv, Instruction::Mod] {
            let program = Bytecode {
                version: BYTECODE_VERSION,
                slots: 0,
                functions: Vec::new(),
                code: vec![Instruction::Push(1), op, Instruction::Halt],
            };
            assert!(verify(&program).is_err());
        }
    }
}

#[cfg(test)]
mod floating_point_tests {
    use super::*;

    #[test]
    fn float_arithmetic_and_wire_roundtrip() {
        let source = "print(1.5 + 2, 5 / 2, -2.0 * 3, 5.5 // 2, -5.5 % 2)";
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "3.5 2.5 -6.0 2.0 0.5\n");
        let program = compile_source(source, "ai").unwrap();
        assert_eq!(execute(&program).unwrap(), expected);
        let wire = crate::bytecode_format::encode(&program).unwrap();
        assert_eq!(u16::from_le_bytes([wire[8], wire[9]]), 5);
        let decoded = crate::bytecode_format::decode(&wire).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn mixed_numeric_comparisons_are_exact() {
        let source = "print(1 == 1.0, 9007199254740993 > 9007199254740992.0)";
        assert_eq!(execute_source(source, "ai").unwrap(), "true true\n");
    }

    #[test]
    fn float_errors_are_numbered() {
        assert_eq!(execute_source("1 / 0.0", "ai").unwrap_err().code, 4002);
        assert_eq!(
            execute_source("1e308 * 1e308", "ai").unwrap_err().code,
            4003
        );
    }

    #[test]
    fn verifier_rejects_nonfinite_constants() {
        let program = Bytecode {
            version: BYTECODE_VERSION,
            slots: 0,
            functions: Vec::new(),
            code: vec![
                Instruction::PushFloat(f64::NAN.to_bits()),
                Instruction::Halt,
            ],
        };
        assert!(verify(&program).is_err());
    }
}

#[cfg(test)]
mod typed_float_tests {
    use super::*;

    #[test]
    fn typed_float_function_matches_evaluator_and_roundtrip() {
        let source = "fn half(x: float): float { return x / 2 }\nprint(half(5.0))";
        let program = compile_source(source, "ai").unwrap();
        assert_eq!(program.functions[0].return_type, Some(ValueType::Float));
        assert_eq!(
            program.functions[0].parameter_types,
            vec![Some(ValueType::Float)]
        );
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "2.5\n");
        assert_eq!(execute(&program).unwrap(), expected);
        let wire = crate::bytecode_format::encode(&program).unwrap();
        let decoded = crate::bytecode_format::decode(&wire).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn float_signature_alone_requires_v5() {
        let program = compile_source("fn identity(x: float): float { return x }", "ai").unwrap();
        let wire = crate::bytecode_format::encode(&program).unwrap();
        assert_eq!(u16::from_le_bytes([wire[8], wire[9]]), 5);
        assert_eq!(crate::bytecode_format::decode(&wire).unwrap(), program);
    }

    #[test]
    fn wrong_float_return_type_is_rejected() {
        let source = "fn f(x: float): float { return 1 }\nprint(f(2.0))";
        assert_eq!(execute_source(source, "ai").unwrap_err().code, 4004);
    }
}

#[cfg(test)]
mod list_value_tests {
    use super::*;

    #[test]
    fn list_creation_indexing_len_and_wire_roundtrip() {
        let source = "let xs = [1, [2.0, 3], \"ž\"]\nprint(xs, xs[1][-1], len(xs), \"žx\"[0])";
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "[1, [2.0, 3], ž] 3 3 ž\n");
        let program = compile_source(source, "ai").unwrap();
        assert_eq!(execute(&program).unwrap(), expected);
        let wire = crate::bytecode_format::encode(&program).unwrap();
        assert_eq!(u16::from_le_bytes([wire[8], wire[9]]), 6);
        let decoded = crate::bytecode_format::decode(&wire).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn empty_lists_and_numeric_equality() {
        let source = "print(len([]), [1, [2]] == [1.0, [2.0]], [1] != [2])";
        assert_eq!(execute_source(source, "ai").unwrap(), "0 true true\n");
    }

    #[test]
    fn invalid_indices_and_malformed_bytecode_are_rejected() {
        for source in ["[][0]", "[1][-2]", "[1][0.5]"] {
            assert_eq!(execute_source(source, "ai").unwrap_err().code, 4004);
        }
        for op in [Instruction::MakeList(1), Instruction::Index] {
            let program = Bytecode {
                version: BYTECODE_VERSION,
                slots: 0,
                functions: Vec::new(),
                code: vec![op, Instruction::Halt],
            };
            assert!(verify(&program).is_err());
        }
    }

    #[test]
    fn shared_list_expansion_remains_bounded() {
        let source = "let x = [1]\nlet i = 0\nwhile i < 20 { x = [x, x] i = i + 1 }";
        assert_eq!(execute_source(source, "ai").unwrap_err().code, 4005);
    }
}

#[cfg(test)]
mod list_arithmetic_tests {
    use super::*;

    #[test]
    fn concatenation_repetition_and_order_match_evaluator() {
        let source = "let a = [1, 2]\nprint(a + [3], a * 2, 2 * a, a * -1)";
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "[1, 2, 3] [1, 2, 1, 2] [1, 2, 1, 2] []\n");
        let program = compile_source(source, "ai").unwrap();
        assert_eq!(execute(&program).unwrap(), expected);
        let wire = crate::bytecode_format::encode(&program).unwrap();
        let decoded = crate::bytecode_format::decode(&wire).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn nested_list_ordering_and_incomparable_types() {
        let source = "print([1, 2] < [1, 3], [[1.0]] <= [[1]], [1] < [1, 2])";
        assert_eq!(execute_source(source, "ai").unwrap(), "true true true\n");
        assert_eq!(
            execute_source("[1] < [\"x\"]", "ai").unwrap_err().code,
            4004
        );
    }

    #[test]
    fn oversized_repetition_fails_before_allocation() {
        assert_eq!(
            execute_source("[1] * 1000000000", "ai").unwrap_err().code,
            4005
        );
        assert_eq!(
            execute_source("print([] * 1000000000)", "ai").unwrap(),
            "[]\n"
        );
    }
}

#[cfg(test)]
mod sequence_iteration_tests {
    use super::*;

    #[test]
    fn list_and_unicode_text_loops_roundtrip() {
        let source = "for x in [1, 2] { print(x) }\nfor c in \"Ž😀\" { print(c) }";
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "1\n2\nŽ\n😀\n");
        let program = compile_source(source, "ai").unwrap();
        assert_eq!(execute(&program).unwrap(), expected);
        let wire = crate::bytecode_format::encode(&program).unwrap();
        let decoded = crate::bytecode_format::decode(&wire).unwrap();
        assert_eq!(execute(&decoded).unwrap(), expected);
    }

    #[test]
    fn sequence_snapshot_break_continue_and_shadowing() {
        let source = "let xs = [1, 2, 3, 4]\nlet x = 99\nfor x in xs {\nxs = []\nif x == 2 { continue }\nif x == 4 { break }\nprint(x)\n}\nprint(x, len(xs))";
        let expected = crate::evaluate_source(source, "ai").unwrap();
        assert_eq!(expected, "1\n3\n99 0\n");
        assert_eq!(execute_source(source, "ai").unwrap(), expected);
    }

    #[test]
    fn sequence_expression_is_evaluated_once() {
        let source = "fn items() { print(9) return [1, 2] }\nfor x in items() { print(x) }";
        assert_eq!(execute_source(source, "ai").unwrap(), "9\n1\n2\n");
    }

    #[test]
    fn empty_sequences_and_invalid_iterables() {
        let source = "for x in [] { print(x) }\nfor x in \"\" { print(x) }";
        assert_eq!(execute_source(source, "ai").unwrap(), "");
        assert_eq!(
            execute_source("for x in 7 { print(x) }", "ai")
                .unwrap_err()
                .code,
            4004
        );
    }
}
