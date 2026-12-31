//! Agents used by the tests of this module.

/// Keeps state everywhere an agent can: a private counter and stack pointer, two memories
/// of which one is private and grows, the random generator, and a tensor handle.
pub(super) const BUSY: &str = r#"
(module
  (import "mielin" "random_u32" (func $random (result i32)))
  (import "mielin" "tensor_ones" (func $ones (param i32 i32) (result i32)))
  (import "mielin" "tensor_add" (func $add (param i32 i32) (result i32)))
  (import "mielin" "tensor_free" (func $free (param i32) (result i32)))
  (import "mielin" "tensor_dot" (func $dot (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (memory $private 1 64)
  (global $count (mut i64) (i64.const 0))
  (global $ratio (mut f64) (f64.const 1))
  (global $sp (mut i32) (i32.const 65536))
  (global $starts (export "starts") (mut i32) (i32.const 0))
  (global $tensor (mut i32) (i32.const 0))
  (start $start)
  (func $start (global.set $starts (i32.add (global.get $starts) (i32.const 1))))
  (func (export "mielin_init") (local $one i32)
    (i32.store (i32.const 0) (i32.const 3))
    (global.set $tensor (call $ones (i32.const 0) (i32.const 1))))
  (func (export "mielin_step") (result i32) (local $old i32) (local $at i32)
    (global.set $count (i64.add (global.get $count) (i64.const 1)))
    (global.set $ratio (f64.mul (global.get $ratio) (f64.const 1.0000001)))
    (global.set $sp (i32.sub (global.get $sp) (i32.const 1)))
    ;; scatter random values over the first memory
    (local.set $at (i32.and (call $random) (i32.const 0xfffc)))
    (i32.store (i32.add (local.get $at) (i32.const 4096)) (call $random))
    ;; tensor = tensor + tensor, then record its square
    (local.set $old (global.get $tensor))
    (global.set $tensor (call $add (local.get $old) (local.get $old)))
    (drop (call $free (local.get $old)))
    (drop (call $dot (global.get $tensor) (global.get $tensor) (i32.const 32)))
    ;; mirror the private globals into visible memory
    (i64.store (i32.const 8) (global.get $count))
    (f64.store (i32.const 16) (global.get $ratio))
    (i32.store (i32.const 24) (global.get $sp))
    (i32.store (i32.const 28) (global.get $starts))
    ;; every fourth step grows the private memory and marks its last page
    (if (i64.eqz (i64.and (global.get $count) (i64.const 3)))
      (then
        (drop (memory.grow $private (i32.const 1)))
        (i64.store $private
          (i32.sub (i32.mul (memory.size $private) (i32.const 65536)) (i32.const 8))
          (global.get $count))))
    (i64.store (i32.const 40)
      (i64.load $private
        (i32.sub (i32.mul (memory.size $private) (i32.const 65536)) (i32.const 8))))
    (i32.const 0)))
"#;

/// Counts in memory, once per millisecond.
pub(super) const COUNTER: &str = r#"
(module
  (memory (export "memory") 1)
  (global $n (mut i64) (i64.const 0))
  (func (export "mielin_step") (result i32)
    (global.set $n (i64.add (global.get $n) (i64.const 1)))
    (i64.store (i32.const 0) (global.get $n))
    (i32.const 1)))
"#;

pub(super) fn module(text: &str) -> Vec<u8> {
    wat::parse_str(text).expect("test module")
}
