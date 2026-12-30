//! Turns input into camera movement. Independent of the window system.

use crate::camera::{max_distance, wrap, Camera, MAX_TILT, MIN_DISTANCE};
use crate::geo::{ecef_to_geodetic, enu, radius};
use glam::{DQuat, DVec2, DVec3};
use std::f64::consts::PI;

pub const WHOLE_EARTH: f64 = 2.2e7;

/// The distance at which the whole body fits the view.
pub fn whole_body() -> f64 {
    crate::body::scaled(WHOLE_EARTH)
}
const GROUND_CLEARANCE: f64 = 2.0;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ArrowMode {
    Fly,
    Orbit,
    Height,
}

#[derive(Clone, Copy)]
struct HeldArrow {
    arrow: Arrow,
    mode: ArrowMode,
    held: f64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DragMode {
    Grab,
    Orbit,
    Height,
}

#[derive(Clone, Copy)]
struct Drag {
    mode: DragMode,
    anchor: Option<DVec3>,
    last: DVec2,
}

#[derive(Clone, Copy)]
struct Flight {
    from_dir: DVec3,
    arc: DQuat,
    from: Camera,
    to: Camera,
    cruise: f64,
    t: f64,
    duration: f64,
    /// The smooth path, when the flight follows one; otherwise the older climb-and-sink.
    curve: Option<crate::flight::Curve>,
}

pub struct Nav {
    pub cam: Camera,
    pub size: DVec2,
    drag: Option<Drag>,
    /// Glide after a drag, as axis times radians per second.
    glide: DVec3,
    zoom_pending: f64,
    zoom_at: DVec2,
    arrows: Vec<HeldArrow>,
    flight: Option<Flight>,
    /// A running flight is held where it is (for a saved image of its middle).
    flight_frozen: bool,
    since_move: f64,
    /// Shaped SpaceMouse axes, held until the device reports new ones, and their scale.
    device: crate::spacemouse::Axes,
    device_sensitivity: f64,
    /// The user's factor for each axis.
    device_speeds: crate::spacemouse::Axes,
    /// The SpaceMouse moved the view last, so the ground must not shift the camera.
    device_led: bool,
    pub altitude: f64,
    /// How far the ground lifted the camera in the last tick, in metres (a diagnostic).
    pub lifted: f64,
    /// While true, the view stands the chosen distance from the ground, however the ground's
    /// height turns out as finer terrain arrives. Later, the camera holds its height instead.
    starting: bool,
}

impl Nav {
    pub fn new(cam: Camera, size: DVec2) -> Self {
        Self {
            cam,
            size,
            drag: None,
            glide: DVec3::ZERO,
            zoom_pending: 0.0,
            zoom_at: DVec2::ZERO,
            arrows: Vec::new(),
            flight: None,
            flight_frozen: false,
            since_move: 0.0,
            device: [0.0; 6],
            device_sensitivity: 1.0,
            device_speeds: [1.0; 6],
            device_led: false,
            altitude: cam.distance,
            lifted: 0.0,
            starting: false,
        }
    }

    /// A view whose distance counts from the terrain, once that is known.
    pub fn starting_above_ground(cam: Camera, size: DVec2) -> Self {
        Self {
            starting: true,
            ..Self::new(cam, size)
        }
    }

    /// Ends the start phase; from here on the camera holds its height over changing ground.
    pub fn finish_start(&mut self) {
        self.starting = false;
    }

    fn aspect(&self) -> f64 {
        self.size.x / self.size.y.max(1.0)
    }

    fn ndc(&self, p: DVec2) -> DVec2 {
        DVec2::new(p.x / self.size.x * 2.0 - 1.0, 1.0 - p.y / self.size.y * 2.0)
    }

    /// Moves the view so that `anchor` lies under the screen position. Returns the rotation.
    fn hold_anchor(&mut self, anchor: DVec3, ndc: DVec2) -> Option<DQuat> {
        let mut total = DQuat::IDENTITY;
        let aspect = self.aspect();
        for _ in 0..3 {
            let p = self.cam.pick(ndc, aspect)?;
            let q = DQuat::from_rotation_arc(p.normalize(), anchor.normalize());
            self.cam.apply_rotation(q);
            total = q * total;
        }
        Some(total)
    }

    fn end_automatic_motion(&mut self) {
        self.starting = false;
        self.flight = None;
        self.glide = DVec3::ZERO;
    }

    /// True while something still changes without further input.
    pub fn is_animating(&self) -> bool {
        (self.flight.is_some() && !self.flight_frozen)
            || self.glide != DVec3::ZERO
            || self.zoom_pending != 0.0
            || !self.arrows.is_empty()
            || !crate::spacemouse_nav::is_at_rest(&self.device)
    }

    pub fn press(&mut self, button: Button, pos: DVec2, mods: Mods) {
        self.end_automatic_motion();
        self.zoom_pending = 0.0;
        let mode = match (button, mods.alt, mods.shift) {
            (Button::Right, ..) | (Button::Left, true, _) => DragMode::Orbit,
            (Button::Left, false, true) => DragMode::Height,
            (Button::Left, false, false) => DragMode::Grab,
        };
        let anchor = (mode == DragMode::Grab)
            .then(|| self.cam.pick(self.ndc(pos), self.aspect()))
            .flatten();
        self.drag = Some(Drag {
            mode,
            anchor,
            last: pos,
        });
    }

    pub fn moved(&mut self, pos: DVec2) {
        let Some(mut drag) = self.drag else { return };
        let delta = pos - drag.last;
        drag.last = pos;
        match drag.mode {
            DragMode::Grab => {
                let ndc = self.ndc(pos);
                match drag.anchor {
                    Some(anchor) => {
                        if let Some(q) = self.hold_anchor(anchor, ndc) {
                            // Smoothed estimate of how fast the hand moves, for the glide.
                            let (axis, angle) = q.to_axis_angle();
                            let dt = self.since_move.max(1.0 / 240.0);
                            let velocity = axis * (angle / dt);
                            self.glide = self.glide.lerp(velocity, 0.5);
                            self.since_move = 0.0;
                        }
                    }
                    // The press missed the globe; start holding once the pointer reaches it.
                    None => drag.anchor = self.cam.pick(ndc, self.aspect()),
                }
            }
            DragMode::Orbit => {
                self.cam.heading -= delta.x * 0.005;
                self.cam.add_tilt(delta.y * 0.005);
            }
            DragMode::Height => {
                self.cam.distance *= (-delta.y * 0.005).exp();
                self.cam.look_around(delta.x * 0.003, 0.0);
            }
        }
        self.drag = Some(drag);
        self.cam.clamp();
    }

    pub fn release(&mut self) {
        let was_grab = self.drag.is_some_and(|d| d.mode == DragMode::Grab);
        self.drag = None;
        // A hand that came to rest before letting go throws nothing.
        if !was_grab || self.since_move > 0.1 {
            self.glide = DVec3::ZERO;
        }
    }

    /// `lines` is positive for scrolling away from the user, which zooms in.
    pub fn scroll(&mut self, lines: f64, pos: DVec2, mods: Mods) {
        self.end_automatic_motion();
        if mods.alt {
            self.cam.add_tilt(-lines * 0.05);
        } else if mods.shift {
            self.cam.look_around(lines * 0.05, 0.0);
        } else {
            self.zoom_pending += lines * 0.25;
            self.zoom_at = pos;
        }
        self.cam.clamp();
    }

    /// The ground point under a screen position, as latitude and longitude. `None` over the sky.
    pub fn ground_at(&self, pos: DVec2) -> Option<(f64, f64)> {
        let p = self.cam.pick(self.ndc(pos), self.aspect())?;
        let (lat, lon, _) = ecef_to_geodetic(p);
        Some((lat, lon))
    }

    /// Holds a running flight where it is, as if time stood still for it.
    pub fn freeze_flight(&mut self) {
        self.flight_frozen = true;
    }

    /// The view a running flight is heading for.
    pub fn flight_goal(&self) -> Option<Camera> {
        self.flight.filter(|_| !self.flight_frozen).map(|f| f.to)
    }

    pub fn arrow_down(&mut self, arrow: Arrow, mods: Mods) {
        if mods.ctrl {
            match arrow {
                Arrow::Up => self.level(0.5),
                Arrow::Down => self.level(2.0),
                _ => {}
            }
            return;
        }
        if self.arrows.iter().any(|a| a.arrow == arrow) {
            return;
        }
        self.end_automatic_motion();
        let mode = if mods.alt {
            ArrowMode::Orbit
        } else if mods.shift {
            ArrowMode::Height
        } else {
            ArrowMode::Fly
        };
        self.arrows.push(HeldArrow {
            arrow,
            mode,
            held: 0.0,
        });
    }

    /// Takes the latest SpaceMouse axes. A moving device ends a flight, as a hand does.
    pub fn set_device(&mut self, axes: crate::spacemouse::Axes, sensitivity: f64) {
        self.device = axes;
        self.device_sensitivity = sensitivity;
        if !crate::spacemouse_nav::is_at_rest(&axes) {
            self.end_automatic_motion();
            self.zoom_pending = 0.0;
        }
    }

    pub fn set_device_speeds(&mut self, speeds: crate::spacemouse::Axes) {
        self.device_speeds = speeds;
    }

    /// The axes, each scaled by its own factor, and the scale of all of them.
    pub fn device(&self) -> (crate::spacemouse::Axes, f64) {
        let axes = std::array::from_fn(|i| self.device[i] * self.device_speeds[i]);
        (axes, self.device_sensitivity)
    }

    fn step_device(&mut self, dt: f64) {
        if crate::spacemouse_nav::is_at_rest(&self.device) {
            return;
        }
        self.device_led = true;
        let (axes, sensitivity) = self.device();
        let s = crate::spacemouse_nav::globe_step(&axes, sensitivity, dt);
        let f = self.cam.ground_forward();
        let (_, _, up) = enu(self.cam.lat, self.cam.lon);
        let dir = f * s.forward + f.cross(up) * s.right;
        let len = dir.length();
        if len > 0.0 {
            let angle = self.cam.distance * len / radius();
            self.cam.apply_rotation(DQuat::from_axis_angle(
                up.cross(dir / len).normalize(),
                angle,
            ));
        }
        self.climb(s.climb);
        self.turn_on_the_spot(s.turn);
        self.cam.add_tilt(s.tilt);
    }

    /// Turns to the right about the camera's own position: the view point swings around it.
    fn turn_on_the_spot(&mut self, angle: f64) {
        if angle == 0.0 {
            return;
        }
        let pos = self.cam.basis().pos;
        self.cam
            .apply_rotation(DQuat::from_axis_angle(pos.normalize(), -angle));
        self.hold_at(pos);
    }

    /// Puts the camera back to `pos` with its heading and tilt, by moving the view point.
    fn hold_at(&mut self, pos: DVec3) {
        for _ in 0..4 {
            let p = self.cam.basis().pos;
            if (p - pos).length() < 1e-4 {
                break;
            }
            self.cam.distance += (pos.length() - p.length()) / self.cam.tilt.cos();
            self.cam.clamp();
            // Not `from_rotation_arc`: it takes anything under 0.2 m on the Earth for no turn.
            let axis = self.cam.basis().pos.normalize().cross(pos.normalize());
            let sin = axis.length();
            if sin > 0.0 {
                self.cam
                    .apply_rotation(DQuat::from_axis_angle(axis / sin, sin.asin()));
            }
        }
    }

    /// Changes the height by the factor `exp(log_factor)` straight up or down: the camera stays
    /// over the same place and keeps its direction, so in a tilted view the view point moves.
    fn climb(&mut self, log_factor: f64) {
        if log_factor == 0.0 {
            return;
        }
        let (st, ct) = self.cam.tilt.sin_cos();
        let from = self.cam.distance;
        // At the ground there is no room left to sink. Without this the view point would creep
        // back while the ground keeps lifting the camera.
        let room = (self.altitude - GROUND_CLEARANCE).max(0.0);
        let to = (from * log_factor.exp())
            .max((from - room / ct).min(from))
            .clamp(MIN_DISTANCE, max_distance());
        // How far, as an angle at the body's centre, the camera stands behind its view point.
        let r = radius() + self.cam.target_h;
        let behind = |d: f64| (d * st).atan2(r + d * ct);
        let angle = behind(to) - behind(from);
        if angle != 0.0 {
            let (_, _, up) = enu(self.cam.lat, self.cam.lon);
            let axis = up.cross(self.cam.ground_forward()).normalize();
            self.cam.apply_rotation(DQuat::from_axis_angle(axis, angle));
        }
        self.cam.distance = to;
    }

    pub fn arrow_up(&mut self, arrow: Arrow) {
        self.arrows.retain(|a| a.arrow != arrow);
    }

    pub fn release_all(&mut self) {
        self.arrows.clear();
        self.release();
    }

    /// Stops a flight or a gliding movement.
    pub fn stop(&mut self) {
        self.end_automatic_motion();
        self.zoom_pending = 0.0;
    }

    fn level(&mut self, factor: f64) {
        let to = Camera {
            distance: self.cam.distance * factor,
            ..self.cam
        };
        self.fly_to(to);
    }

    pub fn whole_body(&mut self) {
        let to = Camera {
            distance: whole_body(),
            tilt: 0.0,
            sky: 0.0,
            ..self.cam
        };
        self.fly_to(to);
    }

    /// Turns the view to face north, keeping where it looks from and how it is tilted.
    pub fn face_north(&mut self) {
        if wrap(self.cam.heading).abs() > 1e-3 {
            self.fly_to(Camera {
                heading: 0.0,
                ..self.cam
            });
        }
    }

    /// One step back towards a familiar view; what is already right is skipped.
    pub fn straighten(&mut self) {
        const EPS: f64 = 1e-3;
        let c = self.cam;
        let to = if wrap(c.heading).abs() > EPS {
            Camera { heading: 0.0, ..c }
        } else if c.total_tilt() > EPS {
            Camera {
                tilt: 0.0,
                sky: 0.0,
                ..c
            }
        } else if c.distance < whole_body() * 0.99 {
            Camera {
                distance: whole_body(),
                ..c
            }
        } else {
            Camera { lat: 0.0, ..c }
        };
        self.fly_to(to);
    }

    pub fn fly_to(&mut self, mut to: Camera) {
        to.clamp();
        self.starting = false;
        self.flight_frozen = false;
        self.drag = None;
        self.glide = DVec3::ZERO;
        self.zoom_pending = 0.0;
        let from = self.cam;
        let (a, b) = (from.target().normalize(), to.target().normalize());
        let arc = DQuat::from_rotation_arc(a, b);
        let angle = a.dot(b).clamp(-1.0, 1.0).acos();
        // Longer trips climb first, travel high and then sink.
        let cruise = (angle * radius() * 0.8).min(crate::body::scaled(1.5e7));
        let duration = (0.6 + angle * 1.5).min(4.0);
        self.flight = Some(Flight {
            from_dir: a,
            arc,
            from,
            to,
            cruise,
            t: 0.0,
            duration,
            curve: None,
        });
    }

    /// Flies to a view on the smooth path of `crate::flight`: out and in again over a long
    /// hop, turning towards straight down on the way so the body does not swing about. It
    /// starts from wherever the view is now, also in the middle of another flight.
    pub fn fly_smoothly(&mut self, mut to: Camera) {
        to.clamp();
        self.fly_to(to);
        let Some(mut f) = self.flight else { return };
        let angle = f
            .from_dir
            .dot(to.target().normalize())
            .clamp(-1.0, 1.0)
            .acos();
        let k = crate::flight::WIDTH_PER_DISTANCE;
        let curve =
            crate::flight::Curve::new(angle * radius(), f.from.distance * k, to.distance * k);
        f.duration = curve.duration();
        f.curve = Some(curve);
        self.flight = Some(f);
    }

    fn step_flight(&mut self, dt: f64) {
        let Some(mut f) = self.flight.filter(|_| !self.flight_frozen) else {
            return;
        };
        f.t = (f.t + dt / f.duration).min(1.0);
        if let Some(curve) = f.curve {
            self.step_smooth(&mut f, &curve);
            return;
        }
        let s = f.t * f.t * (3.0 - 2.0 * f.t);
        let dir = DQuat::IDENTITY.slerp(f.arc, s) * f.from_dir;
        let (lat, lon, _) = ecef_to_geodetic(dir * radius());
        let log_d = f.from.distance.ln() * (1.0 - s) + f.to.distance.ln() * s;
        let bump = (f.cruise - f.from.distance.max(f.to.distance)).max(0.0) * (PI * s).sin();
        self.cam.lat = lat;
        self.cam.lon = lon;
        self.cam.distance = (log_d.exp() + bump).min(max_distance());
        self.cam.heading = f.from.heading + wrap(f.to.heading - f.from.heading) * s;
        self.cam
            .set_total_tilt(f.from.total_tilt() + (f.to.total_tilt() - f.from.total_tilt()) * s);
        if f.t >= 1.0 {
            self.cam.lat = f.to.lat;
            self.cam.lon = f.to.lon;
            self.cam.distance = f.to.distance;
            self.cam.heading = f.to.heading;
            self.cam.tilt = f.to.tilt;
            self.cam.sky = f.to.sky;
            self.flight = None;
        } else {
            self.flight = Some(f);
        }
    }

    fn step_smooth(&mut self, f: &mut Flight, curve: &crate::flight::Curve) {
        let st = curve.at(f.t);
        let dir = DQuat::IDENTITY.slerp(f.arc, st.along) * f.from_dir;
        // The ground is not a sphere: the radius is blended between the two ends, so the
        // start and the end line up with the views given.
        let (r0, r1) = (f.from.target().length(), f.to.target().length());
        let (lat, lon, _) = ecef_to_geodetic(dir * (r0 + (r1 - r0) * st.along));
        self.cam.lat = lat;
        self.cam.lon = lon;
        let distance = st.width / crate::flight::WIDTH_PER_DISTANCE;
        self.cam.distance = distance.min(max_distance());
        self.cam.heading = f.from.heading + wrap(f.to.heading - f.from.heading) * st.eased;
        // High above both ends the view turns towards straight down, and back again.
        let rise = (distance / f.from.distance.max(f.to.distance))
            .ln()
            .max(0.0)
            / 4f64.ln();
        let down = rise.min(1.0).powi(2) * (3.0 - 2.0 * rise.min(1.0));
        let tilt = f.from.total_tilt() + (f.to.total_tilt() - f.from.total_tilt()) * st.eased;
        self.cam.set_total_tilt(tilt * (1.0 - down));
        if f.t >= 1.0 {
            self.cam.lat = f.to.lat;
            self.cam.lon = f.to.lon;
            self.cam.distance = f.to.distance;
            self.cam.heading = f.to.heading;
            self.cam.tilt = f.to.tilt;
            self.cam.sky = f.to.sky;
            self.flight = None;
        } else {
            self.flight = Some(*f);
        }
    }

    fn step_arrows(&mut self, dt: f64) {
        for i in 0..self.arrows.len() {
            self.arrows[i].held += dt;
            let HeldArrow { arrow, mode, held } = self.arrows[i];
            // A short press is a small step; held longer it gets faster.
            let rate = (0.25 + held * 1.5).min(3.0);
            match mode {
                ArrowMode::Fly => {
                    let f = self.cam.ground_forward();
                    let (_, _, up) = enu(self.cam.lat, self.cam.lon);
                    let dir = match arrow {
                        Arrow::Up => f,
                        Arrow::Down => -f,
                        Arrow::Right => f.cross(up),
                        Arrow::Left => up.cross(f),
                    };
                    let angle = self.cam.distance * rate * 0.6 * dt / radius();
                    self.cam
                        .apply_rotation(DQuat::from_axis_angle(up.cross(dir).normalize(), angle));
                }
                ArrowMode::Orbit => match arrow {
                    Arrow::Up => self.cam.add_tilt(rate * dt * 0.5),
                    Arrow::Down => self.cam.add_tilt(-rate * dt * 0.5),
                    Arrow::Left => self.cam.heading -= rate * dt * 0.5,
                    Arrow::Right => self.cam.heading += rate * dt * 0.5,
                },
                ArrowMode::Height => match arrow {
                    Arrow::Up => self.cam.distance *= (rate * dt).exp(),
                    Arrow::Down => self.cam.distance *= (-rate * dt).exp(),
                    Arrow::Left => {
                        self.cam.look_around(-rate * dt * 0.5, 0.0);
                    }
                    Arrow::Right => {
                        self.cam.look_around(rate * dt * 0.5, 0.0);
                    }
                },
            }
        }
    }

    fn step_zoom(&mut self, dt: f64) {
        if self.zoom_pending == 0.0 {
            return;
        }
        let step = self.zoom_pending * (1.0 - (-dt * 14.0).exp());
        self.zoom_pending -= step;
        if self.zoom_pending.abs() < 1e-3 {
            self.zoom_pending = 0.0;
        }
        let ndc = self.ndc(self.zoom_at);
        let anchor = self.cam.pick(ndc, self.aspect());
        self.cam.distance *= (-step).exp();
        self.cam.clamp();
        if let Some(anchor) = anchor {
            self.hold_anchor(anchor, ndc);
        }
    }

    fn step_glide(&mut self, dt: f64) {
        if self.drag.is_some() || self.glide == DVec3::ZERO {
            return;
        }
        let speed = self.glide.length();
        if speed * radius() < 1.0 || speed < 1e-5 {
            self.glide = DVec3::ZERO;
            return;
        }
        self.cam
            .apply_rotation(DQuat::from_axis_angle(self.glide / speed, speed * dt));
        self.glide *= (-dt * 3.0).exp();
    }

    /// Advances all motion. `ground` gives the terrain height at a position, when known.
    pub fn tick(&mut self, dt: f64, ground: &dyn Fn(f64, f64) -> Option<f64>) {
        self.tick_over(dt, ground, ground);
    }

    /// Like `tick`, with a second height the camera must also stay above: `floor` is the surface
    /// as drawn, which can stand higher than the finest ground until finer tiles replace it. The
    /// view point and the start phase follow `ground`.
    pub fn tick_over(
        &mut self,
        dt: f64,
        ground: &dyn Fn(f64, f64) -> Option<f64>,
        floor: &dyn Fn(f64, f64) -> Option<f64>,
    ) {
        self.since_move += dt;
        self.lifted = 0.0;
        self.step_flight(dt);
        self.step_arrows(dt);
        self.step_device(dt);
        self.step_zoom(dt);
        self.step_glide(dt);
        self.cam.clamp();
        self.follow_ground(dt, ground, floor);
    }

    fn follow_ground(
        &mut self,
        dt: f64,
        ground: &dyn Fn(f64, f64) -> Option<f64>,
        floor: &dyn Fn(f64, f64) -> Option<f64>,
    ) {
        if self.flight.is_some()
            || self.drag.is_some()
            || !self.arrows.is_empty()
            || self.zoom_pending != 0.0
        {
            self.device_led = false;
        }
        // The view point sits on the terrain, while the camera keeps its height.
        if let Some(h) = ground(self.cam.lat, self.cam.lon).filter(|_| self.starting) {
            self.cam.target_h = h;
        } else if let Some(h) = ground(self.cam.lat, self.cam.lon) {
            let ease = 1.0 - (-dt * 6.0).exp();
            if self.device_led {
                // The camera stays exactly where it was flown to. Ground as high as the camera
                // cannot carry the view point then, which stays some way below it.
                let pos = self.cam.basis().pos;
                let top = ecef_to_geodetic(pos).2 - (self.altitude * 0.5).max(MIN_DISTANCE);
                self.cam.target_h += (h.min(top) - self.cam.target_h) * ease;
                self.hold_at(pos);
            } else {
                let change = (h - self.cam.target_h) * ease;
                self.cam.target_h += change;
                self.cam.distance -= change * self.cam.tilt.cos();
            }
        }
        self.keep_above(floor);
    }

    /// Lifts the camera, if need be, to stand `GROUND_CLEARANCE` over `floor`. Returns whether it
    /// was lifted.
    pub fn keep_above(&mut self, floor: &dyn Fn(f64, f64) -> Option<f64>) -> bool {
        let mut lifted = false;
        for attempt in 0..2 {
            let (lat, lon, h) = ecef_to_geodetic(self.cam.basis().pos);
            let terrain = floor(lat, lon).unwrap_or(0.0);
            let gap = h - terrain - GROUND_CLEARANCE;
            if gap < 0.0 {
                lifted = true;
                self.lifted -= gap;
                if attempt == 0 {
                    // Back along the view line, as the ground always lifted the camera.
                    self.cam.distance -= gap / self.cam.tilt.cos().max(MAX_TILT.cos());
                } else {
                    // The line may climb more slowly than a steep slope, so lift straight up.
                    self.cam.target_h -= gap;
                }
                self.cam.clamp();
            }
            self.altitude = (h - terrain).max(GROUND_CLEARANCE);
            if gap >= 0.0 {
                break;
            }
        }
        lifted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: DVec2 = DVec2::new(1200.0, 800.0);
    const NO_GROUND: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| None;

    fn nav() -> Nav {
        let cam = Camera {
            lat: 0.82,
            lon: 0.2,
            target_h: 0.0,
            distance: 200_000.0,
            heading: 0.3,
            tilt: 0.4,
            sky: 0.0,
        };
        Nav::new(cam, SIZE)
    }

    fn run(n: &mut Nav, seconds: f64) {
        for _ in 0..(seconds * 60.0) as usize {
            n.tick(1.0 / 60.0, NO_GROUND);
        }
    }

    #[test]
    fn dragged_point_stays_under_the_pointer() {
        let mut n = nav();
        let start = DVec2::new(600.0, 400.0);
        let end = DVec2::new(800.0, 300.0);
        let grabbed = n.cam.pick(n.ndc(start), n.aspect()).unwrap();
        n.press(Button::Left, start, Mods::default());
        n.moved(DVec2::new(700.0, 350.0));
        n.moved(end);
        let now = n.cam.pick(n.ndc(end), n.aspect()).unwrap();
        assert!(
            (now - grabbed).length() < 2.0,
            "off by {} m",
            (now - grabbed).length()
        );
    }

    #[test]
    fn drag_follows_the_hand() {
        let mut n = Nav::new(
            Camera {
                heading: 0.0,
                tilt: 0.0,
                ..nav().cam
            },
            SIZE,
        );
        let lon = n.cam.lon;
        n.press(Button::Left, DVec2::new(600.0, 400.0), Mods::default());
        n.moved(DVec2::new(700.0, 400.0));
        // Dragging the ground to the right brings the view further west.
        assert!(n.cam.lon < lon);
    }

    #[test]
    fn glide_needs_a_moving_hand_and_ends() {
        let mut n = nav();
        n.press(Button::Left, DVec2::new(600.0, 400.0), Mods::default());
        n.tick(1.0 / 60.0, NO_GROUND);
        n.moved(DVec2::new(640.0, 400.0));
        n.tick(1.0 / 60.0, NO_GROUND);
        n.release();
        let lon = n.cam.lon;
        n.tick(1.0 / 60.0, NO_GROUND);
        assert!(n.cam.lon != lon, "keeps gliding after a throw");
        run(&mut n, 10.0);
        assert!(!n.is_animating(), "glide runs out");

        let mut n = nav();
        n.press(Button::Left, DVec2::new(600.0, 400.0), Mods::default());
        n.tick(1.0 / 60.0, NO_GROUND);
        n.moved(DVec2::new(640.0, 400.0));
        run(&mut n, 0.5);
        n.release();
        assert!(!n.is_animating(), "a hand at rest throws nothing");
    }

    #[test]
    fn scroll_zooms_around_the_pointer() {
        let mut n = nav();
        let pos = DVec2::new(900.0, 250.0);
        let before = n.cam.pick(n.ndc(pos), n.aspect()).unwrap();
        let d = n.cam.distance;
        n.scroll(3.0, pos, Mods::default());
        run(&mut n, 1.0);
        assert!(n.cam.distance < d);
        let after = n.cam.pick(n.ndc(pos), n.aspect()).unwrap();
        assert!(
            (after - before).length() < 5.0,
            "off by {} m",
            (after - before).length()
        );
        assert!(!n.is_animating());
    }

    #[test]
    fn scroll_back_returns_to_the_same_distance() {
        let mut n = nav();
        let d = n.cam.distance;
        let pos = DVec2::new(600.0, 400.0);
        n.scroll(2.0, pos, Mods::default());
        run(&mut n, 1.0);
        n.scroll(-2.0, pos, Mods::default());
        run(&mut n, 1.0);
        assert!((n.cam.distance / d - 1.0).abs() < 0.01);
    }

    #[test]
    fn right_drag_orbits_and_keeps_the_view_point() {
        let mut n = nav();
        let (lat, lon, heading, tilt) = (n.cam.lat, n.cam.lon, n.cam.heading, n.cam.tilt);
        n.press(Button::Right, DVec2::new(600.0, 400.0), Mods::default());
        n.moved(DVec2::new(650.0, 440.0));
        assert_eq!((n.cam.lat, n.cam.lon), (lat, lon));
        assert!(n.cam.heading != heading);
        assert!(n.cam.tilt > tilt, "dragging down goes towards the horizon");
    }

    #[test]
    fn tilt_goes_past_the_horizon_up_to_straight_up() {
        let mut n = nav();
        n.press(Button::Right, DVec2::ZERO, Mods::default());
        n.moved(DVec2::new(0.0, 5000.0));
        assert_eq!(n.cam.tilt, MAX_TILT);
        assert!((n.cam.total_tilt() - std::f64::consts::PI).abs() < 1e-9);
        assert!(
            n.cam.basis().look.dot(enu(n.cam.lat, n.cam.lon).2) > 0.99,
            "looks up"
        );
        n.moved(DVec2::new(0.0, -5000.0));
        assert_eq!((n.cam.tilt, n.cam.sky), (0.0, 0.0));
    }

    #[test]
    fn raising_the_head_keeps_the_camera_in_place() {
        let mut n = nav();
        n.cam.set_total_tilt(MAX_TILT);
        let before = n.cam.basis().pos;
        n.cam.add_tilt(0.6);
        assert!((n.cam.basis().pos - before).length() < 1e-6);
        assert!(n.cam.sky > 0.59);
    }

    #[test]
    fn shift_drag_up_climbs() {
        let mut n = nav();
        let d = n.cam.distance;
        n.press(
            Button::Left,
            DVec2::new(600.0, 400.0),
            Mods {
                shift: true,
                ..Mods::default()
            },
        );
        n.moved(DVec2::new(600.0, 300.0));
        assert!(n.cam.distance > d);
    }

    #[test]
    fn arrows_fly_in_the_view_direction() {
        let mut n = nav();
        let before = n.cam.target();
        let forward = n.cam.ground_forward();
        n.arrow_down(Arrow::Up, Mods::default());
        run(&mut n, 0.5);
        n.arrow_up(Arrow::Up);
        let moved = n.cam.target() - before;
        assert!(moved.normalize().dot(forward) > 0.99);
        assert!(!n.is_animating(), "stops right away when let go");
    }

    #[test]
    fn right_arrow_flies_right_of_the_view() {
        let mut n = nav();
        let before = n.cam.target();
        let right = n.cam.basis().right;
        n.arrow_down(Arrow::Right, Mods::default());
        run(&mut n, 0.5);
        n.arrow_up(Arrow::Right);
        assert!((n.cam.target() - before).normalize().dot(right) > 0.99);
    }

    #[test]
    fn arrow_keeps_its_meaning_when_modifiers_change() {
        let mut n = nav();
        let d = n.cam.distance;
        n.arrow_down(Arrow::Up, Mods::default());
        n.arrow_down(
            Arrow::Up,
            Mods {
                shift: true,
                ..Mods::default()
            },
        );
        run(&mut n, 0.5);
        assert_eq!(n.cam.distance, d, "still flying, not climbing");
    }

    #[test]
    fn ctrl_arrows_move_one_level() {
        let mut n = nav();
        let d = n.cam.distance;
        n.arrow_down(
            Arrow::Up,
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        run(&mut n, 2.0);
        assert!((n.cam.distance / (d * 0.5) - 1.0).abs() < 1e-6);
    }

    fn smooth_to(n: &mut Nav, lat: f64, lon: f64, distance: f64) {
        let to = Camera {
            lat,
            lon,
            distance,
            ..n.cam
        };
        n.fly_smoothly(to);
    }

    #[test]
    fn ground_under_the_pointer_is_found_and_the_sky_is_not() {
        let n = nav();
        let (lat, lon) = n.ground_at(DVec2::new(600.0, 400.0)).unwrap();
        assert!((lat - n.cam.lat).abs() < 1e-6 && (lon - n.cam.lon).abs() < 1e-6);
        let mut high = nav();
        high.cam.distance = whole_body() * 3.0;
        assert!(high.ground_at(DVec2::new(2.0, 2.0)).is_none());
    }

    #[test]
    fn smooth_flight_ends_exactly_and_stops() {
        let mut n = nav();
        n.cam.tilt = 0.6;
        n.cam.heading = 0.4;
        let tilt = n.cam.tilt;
        smooth_to(&mut n, 0.3, 1.0, 2.0e4);
        assert!(n.is_animating() && n.flight_goal().is_some());
        run(&mut n, 8.0);
        assert!(!n.is_animating() && n.flight_goal().is_none());
        assert!((n.cam.lat - 0.3).abs() < 1e-9 && (n.cam.lon - 1.0).abs() < 1e-9);
        assert!((n.cam.distance - 2.0e4).abs() < 1e-6);
        assert_eq!(
            (n.cam.tilt, n.cam.heading),
            (tilt, 0.4),
            "the user's heading and tilt come back"
        );
    }

    #[test]
    fn short_hops_keep_the_tilt_and_long_ones_look_down_on_the_way() {
        let mut short = nav();
        short.cam.distance = 1.0e4;
        short.cam.tilt = 0.8;
        let d = short.cam.distance;
        let to = Camera {
            lat: short.cam.lat + 1.0e3 / 6.4e6,
            distance: d,
            ..short.cam
        };
        short.fly_smoothly(to);
        let mut least = 1.0f64;
        let mut long = nav();
        long.cam.distance = 1.0e4;
        long.cam.tilt = 0.8;
        smooth_to(&mut long, 0.0, 3.0, 1.0e4);
        let mut least_long = 1.0f64;
        for _ in 0..400 {
            short.tick(0.02, NO_GROUND);
            long.tick(0.02, NO_GROUND);
            least = least.min(short.cam.tilt / 0.8);
            least_long = least_long.min(long.cam.tilt / 0.8);
        }
        assert!(least > 0.9, "short {least}");
        assert!(least_long < 0.05, "long {least_long}");
    }

    #[test]
    fn smooth_flight_moves_without_jumps_and_stays_outside_the_body() {
        let mut n = nav();
        n.cam.tilt = 1.2;
        smooth_to(&mut n, -0.5, -2.5, 3.0e3);
        let mut last = n.cam.target();
        let mut peak: f64 = 0.0;
        while n.is_animating() {
            n.tick(1.0 / 60.0, NO_GROUND);
            let t = n.cam.target();
            assert!(
                (t - last).length() < 0.1 * n.cam.distance.max(1.0e5),
                "jump of {} m",
                (t - last).length()
            );
            last = t;
            let pos = n.cam.basis().pos;
            assert!(
                pos.length() > crate::geo::radius() * 0.999,
                "inside the body"
            );
            peak = peak.max(n.cam.distance);
        }
        assert!(peak > 5.0e6, "a long hop climbs, peak {peak}");
    }

    #[test]
    fn smooth_flight_takes_the_short_way_over_the_antimeridian() {
        let mut n = nav();
        n.cam.lon = 3.0;
        let d = n.cam.distance;
        smooth_to(&mut n, 0.0, -3.0, d);
        let mut crossed = false;
        while n.is_animating() {
            n.tick(0.02, NO_GROUND);
            assert!(n.cam.lon.abs() > 2.9, "went the long way: {}", n.cam.lon);
            crossed |= n.cam.lon < 0.0 && n.cam.lon > -std::f64::consts::PI;
        }
        assert!(crossed);
    }

    #[test]
    fn smooth_flight_reaches_the_poles() {
        let mut n = nav();
        smooth_to(&mut n, std::f64::consts::FRAC_PI_2, 1.0, 5.0e4);
        run(&mut n, 8.0);
        assert!(n.cam.lat > 1.55 && n.cam.distance == 5.0e4);
        assert!(n.cam.target().is_finite());
    }

    #[test]
    fn a_new_flight_starts_from_where_the_view_is() {
        let mut n = nav();
        smooth_to(&mut n, 0.5, 2.0, 1.0e4);
        for _ in 0..60 {
            n.tick(0.02, NO_GROUND);
        }
        let here = n.cam.target();
        smooth_to(&mut n, -0.5, 0.0, 1.0e4);
        n.tick(0.0, NO_GROUND);
        assert!(
            (n.cam.target() - here).length() < 1.0,
            "no jump at the start"
        );
        n.press(Button::Left, DVec2::new(10.0, 10.0), Mods::default());
        assert!(!n.is_animating(), "a touch ends it at once");
        assert!((n.cam.target() - here).length() < 1.0);
    }

    #[test]
    fn a_flight_never_dips_below_rising_ground() {
        let mut n = nav();
        n.cam.distance = 2.0e3;
        n.cam.tilt = 1.3;
        let ground: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(1500.0);
        let (lat, lon) = (n.cam.lat, n.cam.lon);
        smooth_to(&mut n, lat + 0.01, lon, 800.0);
        for _ in 0..600 {
            n.tick(0.02, ground);
            let (_, _, h) = ecef_to_geodetic(n.cam.basis().pos);
            assert!(h >= 1500.0 - 1.0, "below the ground: {h}");
        }
    }

    #[test]
    fn the_flight_goal_is_the_end_view() {
        let mut n = nav();
        smooth_to(&mut n, 0.1, 0.2, 7.0e3);
        let g = n.flight_goal().unwrap();
        assert_eq!((g.lat, g.lon, g.distance), (0.1, 0.2, 7.0e3));
    }

    #[test]
    fn straighten_takes_the_documented_steps() {
        let mut n = nav();
        n.straighten();
        run(&mut n, 5.0);
        assert!(n.cam.heading.abs() < 1e-9 && n.cam.tilt > 0.1);
        n.straighten();
        run(&mut n, 5.0);
        assert!(n.cam.tilt.abs() < 1e-9 && n.cam.distance < WHOLE_EARTH);
        n.straighten();
        run(&mut n, 5.0);
        assert_eq!(n.cam.distance, WHOLE_EARTH);
        assert!(n.cam.lat > 0.5);
        n.straighten();
        run(&mut n, 5.0);
        assert!(n.cam.lat.abs() < 1e-9);
    }

    #[test]
    fn long_flight_climbs_and_a_new_input_ends_it() {
        let mut n = nav();
        let to = Camera {
            lat: -0.5,
            lon: 2.5,
            ..n.cam
        };
        n.fly_to(to);
        let mut highest: f64 = 0.0;
        for _ in 0..60 {
            n.tick(1.0 / 60.0, NO_GROUND);
            highest = highest.max(n.cam.distance);
        }
        assert!(highest > 1_000_000.0);
        assert!(n.is_animating());
        n.press(Button::Left, DVec2::new(600.0, 400.0), Mods::default());
        assert!(!n.is_animating());
    }

    #[test]
    fn camera_stays_over_the_drawn_surface_without_falling_when_it_drops() {
        let cam = Camera {
            distance: 300.0,
            tilt: 1.2,
            ..nav().cam
        };
        let mut n = Nav::new(cam, SIZE);
        let fine: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(1000.0);
        let drawn: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(1300.0);
        let height = |n: &Nav| ecef_to_geodetic(n.cam.basis().pos).2;
        for _ in 0..120 {
            n.tick_over(1.0 / 60.0, fine, drawn);
            assert!(
                height(&n) >= 1300.0 + GROUND_CLEARANCE - 1e-6,
                "under the drawn surface: {}",
                height(&n)
            );
        }
        // Finer tiles arrive and the drawn surface drops to the real ground: no fall.
        let before = height(&n);
        for _ in 0..120 {
            n.tick_over(1.0 / 60.0, fine, fine);
            assert!(
                height(&n) >= before - 1e-6,
                "fell from {before} to {}",
                height(&n)
            );
        }
        // And nothing keeps the camera up: it can come down to the ground by zooming.
        n.cam.distance = 5.0;
        n.tick_over(1.0 / 60.0, fine, fine);
        assert!(height(&n) < 1100.0, "raised floor stays: {}", height(&n));
    }

    #[test]
    fn camera_keeps_clear_of_rising_ground() {
        let mut n = Nav::new(
            Camera {
                distance: 300.0,
                tilt: 0.0,
                ..nav().cam
            },
            SIZE,
        );
        let ground: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(3000.0);
        for _ in 0..240 {
            n.tick(1.0 / 60.0, ground);
            let (_, _, h) = ecef_to_geodetic(n.cam.basis().pos);
            // Allow for the converging step while the view point rises.
            assert!(h > 300.0 - 1.0);
        }
        let (_, _, h) = ecef_to_geodetic(n.cam.basis().pos);
        assert!(h >= 3000.0 + GROUND_CLEARANCE - 0.5, "camera at {h}");
    }

    #[test]
    fn flat_ground_does_not_lift_the_camera() {
        let mut n = Nav::new(
            Camera {
                tilt: 0.0,
                ..nav().cam
            },
            SIZE,
        );
        let (_, _, before) = ecef_to_geodetic(n.cam.basis().pos);
        let ground: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(1500.0);
        run_with(&mut n, ground, 2.0);
        let (_, _, after) = ecef_to_geodetic(n.cam.basis().pos);
        assert!((after - before).abs() < 1.0, "{before} -> {after}");
    }

    #[test]
    fn the_start_distance_counts_from_the_ground() {
        let cam = Camera {
            distance: 500.0,
            tilt: 0.0,
            ..nav().cam
        };
        let mut n = Nav::starting_above_ground(cam, SIZE);
        // First a coarse guess at the terrain, then the real height.
        let coarse: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(1800.0);
        run_with(&mut n, coarse, 0.2);
        let fine: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(2400.0);
        run_with(&mut n, fine, 0.2);
        assert_eq!(n.cam.distance, 500.0);
        let (_, _, h) = ecef_to_geodetic(n.cam.basis().pos);
        assert!((h - 2900.0).abs() < 0.5, "camera at {h}");
        n.finish_start();
        // Now terrain differences no longer carry the camera along.
        let other: &dyn Fn(f64, f64) -> Option<f64> = &|_, _| Some(2300.0);
        run_with(&mut n, other, 2.0);
        let (_, _, later) = ecef_to_geodetic(n.cam.basis().pos);
        assert!((later - 2900.0).abs() < 1.0, "camera moved to {later}");
    }

    #[test]
    fn any_input_ends_the_start_phase() {
        let cam = Camera {
            distance: 500.0,
            tilt: 0.0,
            ..nav().cam
        };
        let mut n = Nav::starting_above_ground(cam, SIZE);
        n.scroll(1.0, DVec2::new(600.0, 400.0), Mods::default());
        assert!(!n.starting);
        let mut n = Nav::starting_above_ground(cam, SIZE);
        n.press(Button::Left, DVec2::new(600.0, 400.0), Mods::default());
        assert!(!n.starting);
        let mut n = Nav::starting_above_ground(cam, SIZE);
        n.whole_body();
        assert!(!n.starting);
    }

    fn run_with(n: &mut Nav, ground: &dyn Fn(f64, f64) -> Option<f64>, seconds: f64) {
        for _ in 0..(seconds * 60.0) as usize {
            n.tick(1.0 / 60.0, ground);
        }
    }

    #[test]
    fn device_moves_the_camera_and_ends_a_flight() {
        let mut n = nav();
        n.whole_body();
        assert!(n.flight.is_some());
        n.set_device([0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 1.0);
        assert!(
            n.flight.is_some(),
            "a resting device leaves the flight alone"
        );
        n.set_device([0.0, 0.5, 0.0, 0.0, 0.0, 0.0], 1.0);
        assert!(n.flight.is_none());
        assert!(n.is_animating());
        let d = n.cam.distance;
        n.tick(0.1, NO_GROUND);
        assert!(n.cam.distance > d);
        n.set_device([0.0; 6], 1.0);
        assert!(!n.is_animating());
    }

    #[test]
    fn device_speed_follows_height_not_frame_rate() {
        let axes = [0.5, 0.3, -0.4, 0.2, 0.5, 0.0];
        let go = |dist: f64, steps: usize| {
            let mut n = nav();
            n.cam.distance = dist;
            n.set_device(axes, 1.0);
            for _ in 0..steps {
                n.tick(1.0 / steps as f64, NO_GROUND);
            }
            n.cam
        };
        let (a, b) = (go(100_000.0, 30), go(100_000.0, 240));
        assert!((a.lat - b.lat).abs() < 1e-3 && (a.lon - b.lon).abs() < 1e-3);
        assert!((a.distance / b.distance - 1.0).abs() < 1e-6);
        assert!((a.heading - b.heading).abs() < 1e-3);
        // Ten times lower, ten times less ground covered.
        let (hi, lo) = (go(100_000.0, 60), go(10_000.0, 60));
        let moved =
            |c: Camera| ((c.lat - 0.82).powi(2) + ((c.lon - 0.2) * 0.82f64.cos()).powi(2)).sqrt();
        assert!(
            (moved(hi) / moved(lo) - 10.0).abs() < 1.5,
            "{} {}",
            moved(hi),
            moved(lo)
        );
    }

    #[test]
    fn device_tilts_past_the_horizon_and_respects_limits() {
        let mut n = nav();
        n.set_device([0.0, 0.0, 0.0, 1.0, 0.0, 0.0], 1.0);
        run(&mut n, 6.0);
        assert!(n.cam.sky > 0.0, "tilting on looks up into the sky");
        assert!(n.cam.total_tilt() <= MAX_TILT + crate::camera::MAX_SKY + 1e-9);
        n.set_device([0.0, 0.0, 0.0, -1.0, 0.0, 0.0], 1.0);
        run(&mut n, 10.0);
        assert_eq!(n.cam.total_tilt(), 0.0);
        n.set_device([0.0, -1.0, 0.0, 0.0, 0.0, 0.0], 1.0);
        run(&mut n, 30.0);
        assert!(n.cam.distance >= crate::camera::MIN_DISTANCE);
    }

    #[test]
    fn device_climbs_and_sinks_straight_up_and_down() {
        for (distance, tilt, heading) in [
            (800.0, 0.0, 0.0),
            (800.0, 0.8, 1.1),
            (20_000.0, 1.3, -2.0),
            (2_000_000.0, 0.9, 0.4),
        ] {
            let mut n = Nav::new(
                Camera {
                    distance,
                    tilt,
                    heading,
                    ..nav().cam
                },
                SIZE,
            );
            n.tick(1.0 / 60.0, NO_GROUND);
            for push in [1.0, -1.0] {
                let (before, cam) = (ecef_to_geodetic(n.cam.basis().pos), n.cam);
                n.set_device([0.0, push, 0.0, 0.0, 0.0, 0.0], 1.0);
                run(&mut n, 0.5);
                let after = ecef_to_geodetic(n.cam.basis().pos);
                let rise = after.2 - before.2;
                assert!(
                    rise * push > 0.2 * before.2,
                    "rose {rise} from {}",
                    before.2
                );
                let drift = ((after.0 - before.0).powi(2)
                    + ((after.1 - before.1) * before.0.cos()).powi(2))
                .sqrt()
                    * radius();
                // The body is not quite a sphere, which leaves a little.
                assert!(
                    drift < 0.01 * rise.abs(),
                    "drifted {drift} m over {rise} m at {distance} m, tilt {tilt}"
                );
                assert_eq!(n.cam.tilt, cam.tilt);
            }
        }
    }

    /// Twists for `seconds` over `ground` and returns the farthest the camera got from its place.
    fn twist(n: &mut Nav, ground: &dyn Fn(f64, f64) -> Option<f64>, seconds: f64) -> f64 {
        let start = n.cam.basis().pos;
        n.set_device([0.0, 0.0, 0.0, 0.0, -1.0, 0.0], 1.0);
        let mut far = 0.0f64;
        for _ in 0..(seconds * 60.0) as usize {
            n.tick(1.0 / 60.0, ground);
            far = far.max((n.cam.basis().pos - start).length());
        }
        // Letting go must not move it either.
        n.set_device([0.0; 6], 1.0);
        for _ in 0..60 {
            n.tick(1.0 / 60.0, ground);
            far = far.max((n.cam.basis().pos - start).length());
        }
        far
    }

    #[test]
    fn device_twist_turns_on_the_spot() {
        for (distance, total_tilt) in [
            (800.0, 0.0),
            (800.0, 1.0),
            (25_000.0, 1.05),
            (25_000.0, MAX_TILT + 0.2),
            (2_000_000.0, 0.7),
        ] {
            let mut n = nav();
            n.cam.distance = distance;
            n.cam.set_total_tilt(total_tilt);
            let (view_point, look) = (n.cam.target(), n.cam.basis());
            let far = twist(&mut n, NO_GROUND, 0.5);
            assert!(
                far < 0.01 + 1e-7 * distance,
                "moved {far} m at {distance} m, tilt {total_tilt}"
            );
            assert!((n.cam.total_tilt() - total_tilt).abs() < 1e-9);
            // Clockwise: what was ahead is now to the left, so the view faces what was right.
            let turned = if total_tilt == 0.0 {
                n.cam.basis().up.dot(look.right)
            } else {
                assert!((n.cam.target() - view_point).length() > 0.1 * distance);
                n.cam.basis().look.dot(look.right)
            };
            assert!(turned > 0.3, "turned {turned} at tilt {total_tilt}");
        }
    }

    #[test]
    fn device_twist_in_mountains_does_not_move_the_camera() {
        // Ridges up to 3000 m, some of them higher than the camera.
        let ground =
            |lat: f64, lon: f64| Some(1500.0 + 1500.0 * (lat * 900.0).sin() * (lon * 700.0).cos());
        for (distance, tilt) in [(25_000.0, 1.05), (12_000.0, 1.4)] {
            let mut n = nav();
            n.cam.distance = distance;
            n.cam.tilt = tilt;
            n.cam.target_h = ground(n.cam.lat, n.cam.lon).unwrap();
            run_with(&mut n, &ground, 3.0);
            let far = twist(&mut n, &ground, 6.0);
            assert!(far < 1.0, "moved {far} m at {distance} m, tilt {tilt}");
            assert!(n.cam.distance.is_finite() && n.cam.distance >= MIN_DISTANCE);
        }
    }

    #[test]
    fn a_hand_on_the_mouse_ends_the_devices_hold_on_the_camera() {
        let mut n = nav();
        n.set_device([0.0, 0.0, 0.0, 0.0, -1.0, 0.0], 1.0);
        n.tick(0.1, NO_GROUND);
        assert!(n.device_led);
        n.set_device([0.0; 6], 1.0);
        n.tick(0.1, NO_GROUND);
        assert!(n.device_led, "resting keeps the camera in place");
        n.press(Button::Left, DVec2::new(100.0, 100.0), Mods::default());
        n.tick(0.1, NO_GROUND);
        assert!(!n.device_led);
    }

    #[test]
    fn device_pushed_into_the_ground_stays_where_it_is() {
        let mut n = Nav::new(
            Camera {
                distance: 300.0,
                tilt: 1.1,
                ..nav().cam
            },
            SIZE,
        );
        let ground = |_: f64, _: f64| Some(0.0);
        n.set_device([0.0, -1.0, 0.0, 0.0, 0.0, 0.0], 1.0);
        for _ in 0..600 {
            n.tick(1.0 / 60.0, &ground);
        }
        let low = n.cam.basis().pos;
        for _ in 0..600 {
            n.tick(1.0 / 60.0, &ground);
        }
        let crept = (n.cam.basis().pos - low).length();
        assert!(crept < 0.5, "crept {crept} m");
        assert!(n.altitude >= GROUND_CLEARANCE - 1e-6);
    }

    #[test]
    fn device_sinking_keeps_two_metres_above_ground() {
        let mut n = Nav::new(
            Camera {
                distance: 500.0,
                tilt: 0.0,
                ..nav().cam
            },
            SIZE,
        );
        let ground = |_: f64, _: f64| Some(120.0);
        n.cam.target_h = 120.0;
        n.set_device([0.0, -1.0, 0.0, 0.0, 0.0, 0.0], 1.0);
        for _ in 0..600 {
            n.tick(1.0 / 60.0, &ground);
        }
        assert!(n.altitude >= 2.0 - 1e-6, "altitude {}", n.altitude);
    }
}
