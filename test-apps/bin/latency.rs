// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

use std::rc::Rc;

use anyhow::anyhow;
use ash::vk;
use clap::Parser;
use gilrs::{Axis, Button, EventType, Gilrs};
use test_apps::{Presenter, Rect};
use winit::{
    dpi::LogicalSize,
    event::{ElementState, Event, KeyEvent, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    keyboard::{KeyCode, PhysicalKey},
    window::WindowBuilder,
};

/// Size of the block, and of each cell in the 8x8 grid, in logical pixels.
const BLOCK_SIZE: f64 = 32.0;
/// Where the block starts in mouse and gamepad mode: the center of the window.
const STARTING_POS: (f64, f64) = (BLOCK_SIZE * 3.5, BLOCK_SIZE * 3.5);
/// Stick values smaller than this are ignored.
const STICK_DEADZONE: f32 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Keyboard,
    Mouse,
    Gamepad,
}

#[derive(Debug, Parser)]
#[command(name = "latency-test")]
#[command(about = "The Magic Mirror latency test app", long_about = None)]
struct Cli {
    /// Mouse mode.
    #[arg(long)]
    mouse: bool,
    #[arg(long)]
    gamepad: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Cli::parse();

    let input_mode = match (args.mouse, args.gamepad) {
        (true, true) => {
            eprintln!("at most one of --mouse and --gamepad must be specified");
            std::process::exit(1);
        }
        (true, false) => InputMode::Mouse,
        (false, true) => InputMode::Gamepad,
        _ => InputMode::Keyboard,
    };

    let mut gilrs = if input_mode == InputMode::Gamepad {
        Some(Gilrs::new().map_err(|e| anyhow!("failed to initialize gamepad support: {e}"))?)
    } else {
        None
    };

    let event_loop = EventLoop::new()?;
    let window = Rc::new(
        WindowBuilder::new()
            .with_title("Latency Test")
            .with_inner_size(LogicalSize::new(BLOCK_SIZE * 8.0, BLOCK_SIZE * 8.0))
            .build(&event_loop)?,
    );

    let mut presenter = Presenter::new(
        window.clone(),
        &[
            vk::PresentModeKHR::MAILBOX,
            vk::PresentModeKHR::IMMEDIATE,
            vk::PresentModeKHR::FIFO,
        ],
    )?;

    // The top-left corner of the block, in logical pixels.
    let mut pos = if input_mode == InputMode::Keyboard {
        // Offscreen until the first keypress.
        (BLOCK_SIZE * -100.0, BLOCK_SIZE * -100.0)
    } else {
        STARTING_POS
    };
    let mut cell: i8 = -1;

    // Redraw as fast as possible, to keep latency low.
    event_loop.set_control_flow(ControlFlow::Poll);
    event_loop.run(move |event, elwt| match event {
        Event::AboutToWait => window.request_redraw(),
        Event::WindowEvent { event, .. } => match event {
            WindowEvent::CloseRequested => elwt.exit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => presenter.resize(),
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(KeyCode::Space),
                        state: ElementState::Pressed,
                        repeat: false,
                        ..
                    },
                ..
            } if input_mode == InputMode::Keyboard => {
                cell = (cell + 1) % 64;
                let (x, y) = (cell % 8, cell / 8);
                pos = (BLOCK_SIZE * x as f64, BLOCK_SIZE * y as f64);
            }
            WindowEvent::CursorMoved { position, .. } if input_mode == InputMode::Mouse => {
                let position = position.to_logical::<f64>(window.scale_factor());
                pos = (position.x - BLOCK_SIZE / 2.0, position.y - BLOCK_SIZE / 2.0);
            }
            WindowEvent::RedrawRequested => {
                if let Some(gilrs) = gilrs.as_mut() {
                    while let Some(ev) = gilrs.next_event() {
                        if let EventType::ButtonPressed(Button::South, _) = ev.event {
                            pos = STARTING_POS;
                        }
                    }

                    for (_, gamepad) in gilrs.gamepads() {
                        let rx = deadzone(gamepad.value(Axis::RightStickX));
                        let ry = deadzone(gamepad.value(Axis::RightStickY));

                        // Stick Y points up, window Y points down.
                        pos.0 += rx as f64;
                        pos.1 -= ry as f64;
                    }
                }

                let scale = window.scale_factor();
                let block = Rect {
                    x: (pos.0 * scale).round() as i32,
                    y: (pos.1 * scale).round() as i32,
                    width: (BLOCK_SIZE * scale).round() as u32,
                    height: (BLOCK_SIZE * scale).round() as u32,
                    color: [1.0, 1.0, 1.0, 1.0],
                };

                if let Err(e) = presenter.draw([0.0, 0.0, 0.0, 1.0], &[block]) {
                    eprintln!("render failed: {e:#}");
                    elwt.exit();
                }
            }
            _ => (),
        },
        _ => (),
    })?;

    Ok(())
}

fn deadzone(value: f32) -> f32 {
    if value.abs() < STICK_DEADZONE {
        0.0
    } else {
        value
    }
}
