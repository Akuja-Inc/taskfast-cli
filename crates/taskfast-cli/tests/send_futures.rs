// SPDX-License-Identifier: MIT
//! The public command futures must stay `Send` so library callers can spawn them.

use taskfast_cli::cmd::{escrow, task, Ctx};

fn assert_send<T: Send>(_: T) {}

#[allow(dead_code)]
fn command_futures_are_send(ctx: &Ctx, escrow_cmd: escrow::Command, task_cmd: task::Command) {
    assert_send(escrow::run(ctx, escrow_cmd));
    assert_send(task::run(ctx, task_cmd));
}

#[test]
fn compiles_only_while_the_command_futures_are_send() {}
