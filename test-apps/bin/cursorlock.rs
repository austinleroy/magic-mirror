// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

//! Tests pointer locking. The cursor starts locked and hidden, and relative
//! mouse motion pans a checkerboard, the way mouse look turns a camera in a
//! first-person game. Escape toggles the lock.

use std::rc::Rc;

use ash::vk;
use test_apps::{Presenter, Rect};
use winit::{
    dpi::LogicalSize,
    event::{DeviceEvent, ElementState, Event, KeyEvent, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    keyboard::{KeyCode, PhysicalKey},
    window::{CursorGrabMode, Window, WindowBuilder},
};

/// Checkerboard tile size, in logical pixels.
const TILE_SIZE: f64 = 64.0;

const BACKGROUND: [f32; 4] = [0.06, 0.09, 0.16, 1.0];
const TILE: [f32; 4] = [0.2, 0.25, 0.33, 1.0];
// Tailwind teal-200 and rose-300, as in the original Bevy scene.
const CROSSHAIR_LOCKED: [f32; 4] = [0.6, 0.96, 0.89, 1.0];
const CROSSHAIR_UNLOCKED: [f32; 4] = [0.99, 0.64, 0.69, 1.0];

fn main() -> anyhow::Result<()> {
    let event_loop = EventLoop::new()?;
    let window = Rc::new(
        WindowBuilder::new()
            .with_title("Cursor Lock Test")
            .with_inner_size(LogicalSize::new(1280.0, 720.0))
            .build(&event_loop)?,
    );

    let mut presenter = Presenter::new(window.clone(), &[vk::PresentModeKHR::FIFO])?;

    eprintln!("press escape to toggle the cursor lock");
    let mut locked = true;
    set_cursor_lock(&window, locked);

    // How far the view has panned, in logical pixels.
    let mut offset = (0.0_f64, 0.0_f64);

    event_loop.set_control_flow(ControlFlow::Wait);
    window.request_redraw();
    event_loop.run(move |event, elwt| match event {
        Event::DeviceEvent {
            event: DeviceEvent::MouseMotion { delta },
            ..
        } if locked => {
            // Like turning a camera, the world moves opposite to the mouse.
            offset.0 -= delta.0;
            offset.1 -= delta.1;
            window.request_redraw();
        }
        Event::WindowEvent { event, .. } => match event {
            WindowEvent::CloseRequested => elwt.exit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                presenter.resize();
                window.request_redraw();
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(KeyCode::Escape),
                        state: ElementState::Pressed,
                        repeat: false,
                        ..
                    },
                ..
            } => {
                locked = !locked;
                set_cursor_lock(&window, locked);
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let rects = scene(&window, offset, locked);
                if let Err(e) = presenter.draw(BACKGROUND, &rects) {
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

fn set_cursor_lock(window: &Window, locked: bool) {
    if locked {
        // Not every platform supports locking (X11 doesn't), so fall back to
        // confining the cursor to the window.
        if let Err(e) = window
            .set_cursor_grab(CursorGrabMode::Locked)
            .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
        {
            eprintln!("failed to grab cursor: {e}");
        }
    } else if let Err(e) = window.set_cursor_grab(CursorGrabMode::None) {
        eprintln!("failed to release cursor: {e}");
    }

    window.set_cursor_visible(!locked);
}

/// The checkerboard, panned by `offset`, with a crosshair in the center.
fn scene(window: &Window, offset: (f64, f64), locked: bool) -> Vec<Rect> {
    let scale = window.scale_factor();
    let size = window.inner_size().to_logical::<f64>(scale);
    let to_px = |v: f64| (v * scale).round() as i32;
    let mut rects = Vec::new();

    // Tiles whose world position is (i, j) * TILE_SIZE are drawn at that
    // position plus the offset. Only draw the visible ones.
    let first_i = (-offset.0 / TILE_SIZE).floor() as i64;
    let first_j = (-offset.1 / TILE_SIZE).floor() as i64;
    let count_i = (size.width / TILE_SIZE).ceil() as i64 + 1;
    let count_j = (size.height / TILE_SIZE).ceil() as i64 + 1;
    let tile_px = (TILE_SIZE * scale).round() as u32;

    for j in first_j..first_j + count_j {
        for i in first_i..first_i + count_i {
            if (i + j).rem_euclid(2) != 0 {
                continue;
            }

            rects.push(Rect {
                x: to_px(i as f64 * TILE_SIZE + offset.0),
                y: to_px(j as f64 * TILE_SIZE + offset.1),
                width: tile_px,
                height: tile_px,
                color: TILE,
            });
        }
    }

    let color = if locked {
        CROSSHAIR_LOCKED
    } else {
        CROSSHAIR_UNLOCKED
    };
    let (cx, cy) = (size.width / 2.0, size.height / 2.0);
    let (arm, thickness) = (12.0, 2.0);
    rects.push(Rect {
        x: to_px(cx - arm),
        y: to_px(cy - thickness / 2.0),
        width: to_px(arm * 2.0) as u32,
        height: to_px(thickness) as u32,
        color,
    });
    rects.push(Rect {
        x: to_px(cx - thickness / 2.0),
        y: to_px(cy - arm),
        width: to_px(thickness) as u32,
        height: to_px(arm * 2.0) as u32,
        color,
    });

    rects
}
