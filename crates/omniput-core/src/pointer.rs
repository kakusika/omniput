//! Pointer speed measurement worker and protobuf conversion helpers for
//! `omniput-core`.

#[cfg(feature = "network")]
use std::sync::Arc;
#[cfg(feature = "network")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "network")]
use std::sync::mpsc;
#[cfg(feature = "network")]
use std::thread::{self, JoinHandle};
#[cfg(feature = "network")]
use std::time::{Duration, Instant};

use omniput_backend::{OsPointerSettings, PointerEnvironment};
#[cfg(feature = "network")]
use omniput_backend::{
    AccelVerdict, PointerMeasureAnalyzer, PointerMeasureReport, PointerMeasureTap,
};
#[cfg(feature = "network")]
use omniput_net::Fingerprint;
use omniput_proto::ipc_wire::ipc::{
    HyprlandDevicePointerInfo, HyprlandPointerSettingsInfo, PointerSettingsInfo, ScreenOutputInfo,
    WindowsPointerSettingsInfo,
};
#[cfg(feature = "network")]
use omniput_proto::ipc_wire::ipc::{
    AccelVerdict as IpcAccelVerdict, MeasurePointerResponse, PointerSpeedBucket,
};
#[cfg(feature = "network")]
use omniput_proto::net_wire::net::{
    NetAccelVerdict, NetHyprlandDevicePointer, NetHyprlandPointerSettings, NetPointerSettings,
    NetPointerSpeedBucket, NetScreenOutput, NetWindowsPointerSettings, PointerMeasureResult,
};

#[cfg(feature = "network")]
use crate::daemon::{CoreMsg, EmitCmd};

#[cfg(feature = "network")]
const SAMPLE_POLL_STEP: Duration = Duration::from_millis(15);
#[cfg(feature = "network")]
const END_SETTLE_WAIT: Duration = Duration::from_millis(20);
#[cfg(feature = "network")]
const EMIT_QUERY_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(feature = "network")]
pub(crate) struct MeasureWorkerParams {
    pub controller_fp: Fingerprint,
    pub session_id: u64,
    pub duration_ms: u32,
    pub env: PointerEnvironment,
    pub tap: Arc<PointerMeasureTap>,
    pub emit_tx: mpsc::Sender<EmitCmd>,
    pub core_tx: mpsc::Sender<CoreMsg>,
    pub cancel: Arc<AtomicBool>,
}

#[cfg(feature = "network")]
pub(crate) fn spawn_measure_worker(params: MeasureWorkerParams) -> std::io::Result<JoinHandle<()>> {
    let MeasureWorkerParams {
        controller_fp,
        session_id,
        duration_ms,
        env,
        tap,
        emit_tx,
        core_tx,
        cancel,
    } = params;
    thread::Builder::new()
        .name("omniput-core-measure".to_string())
        .spawn(move || {
            let mut analyzer = PointerMeasureAnalyzer::new();
            tap.begin();

            let (start_tx, start_rx) = mpsc::channel();
            if emit_tx.send(EmitCmd::StartPointerMeasure(start_tx)).is_ok() {
                let _ = start_rx.recv_timeout(EMIT_QUERY_TIMEOUT);
            }

            let started = Instant::now();
            let deadline = started + Duration::from_millis(u64::from(duration_ms.max(1)));
            while !cancel.load(Ordering::Acquire) {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let rem = deadline
                    .saturating_duration_since(now)
                    .min(SAMPLE_POLL_STEP);
                thread::sleep(rem);
                analyzer.ingest_from_tap(&tap, &env.outputs);
            }

            let (stop_tx, stop_rx) = mpsc::channel();
            if emit_tx.send(EmitCmd::StopPointerMeasure(stop_tx)).is_ok() {
                let _ = stop_rx.recv_timeout(EMIT_QUERY_TIMEOUT);
            }

            if !cancel.load(Ordering::Acquire) {
                thread::sleep(END_SETTLE_WAIT);
            }
            tap.end();
            analyzer.ingest_from_tap(&tap, &env.outputs);

            if !cancel.load(Ordering::Acquire) {
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                let report = analyzer.finalize(elapsed_ms.max(1), env.outputs);
                let _ = core_tx.send(CoreMsg::PointerMeasureCompleted {
                    controller_fp,
                    session_id,
                    report,
                    settings: env.settings,
                });
            }
        })
}

#[cfg(feature = "network")]
pub(crate) fn pointer_env_to_net(env: &PointerEnvironment) -> NetPointerSettings {
    os_settings_to_net(&env.settings, &env.outputs)
}

#[cfg(feature = "network")]
pub(crate) fn os_settings_to_net(
    settings: &OsPointerSettings,
    outputs: &[omniput_backend::ScreenOutput],
) -> NetPointerSettings {
    NetPointerSettings {
        os: settings.os.clone(),
        windows: settings
            .windows
            .as_ref()
            .map(|w| NetWindowsPointerSettings {
                speed: w.speed,
                enhance_pointer_precision: w.enhance_pointer_precision,
                threshold1: w.threshold1,
                threshold2: w.threshold2,
            }),
        hyprland: settings
            .hyprland
            .as_ref()
            .map(|h| NetHyprlandPointerSettings {
                sensitivity: h.sensitivity.unwrap_or(0.0),
                sensitivity_set: h.sensitivity.is_some(),
                accel_profile: h.accel_profile.clone().unwrap_or_default(),
                accel_profile_set: h.accel_profile.is_some(),
                devices: h
                    .devices
                    .iter()
                    .map(|d| NetHyprlandDevicePointer {
                        name: d.name.clone(),
                        default_speed: d.default_speed.unwrap_or(0.0),
                        has_default_speed: d.default_speed.is_some(),
                        sensitivity: d.sensitivity.unwrap_or(0.0),
                        sensitivity_set: d.sensitivity.is_some(),
                        accel_profile: d.accel_profile.clone().unwrap_or_default(),
                        accel_profile_set: d.accel_profile.is_some(),
                    })
                    .collect(),
            }),
        outputs: outputs.iter().map(screen_output_to_net).collect(),
    }
}

#[cfg(feature = "network")]
fn screen_output_to_net(o: &omniput_backend::ScreenOutput) -> NetScreenOutput {
    NetScreenOutput {
        name: o.name.clone(),
        x: o.x,
        y: o.y,
        width: o.width,
        height: o.height,
        scale: o.scale,
        dpi: o.dpi,
        primary: o.primary,
    }
}

#[cfg(feature = "network")]
pub(crate) fn net_output_to_ipc(o: &NetScreenOutput) -> ScreenOutputInfo {
    ScreenOutputInfo {
        name: o.name.clone(),
        x: o.x,
        y: o.y,
        width: o.width,
        height: o.height,
        scale: o.scale,
        dpi: o.dpi,
        primary: o.primary,
    }
}

#[cfg(feature = "network")]
pub(crate) fn net_settings_to_ipc(net: &NetPointerSettings) -> PointerSettingsInfo {
    PointerSettingsInfo {
        os: net.os.clone(),
        windows: net.windows.as_ref().map(|w| WindowsPointerSettingsInfo {
            speed: w.speed,
            enhance_pointer_precision: w.enhance_pointer_precision,
            threshold1: w.threshold1,
            threshold2: w.threshold2,
        }),
        hyprland: net.hyprland.as_ref().map(|h| HyprlandPointerSettingsInfo {
            sensitivity: h.sensitivity,
            sensitivity_set: h.sensitivity_set,
            accel_profile: h.accel_profile.clone(),
            accel_profile_set: h.accel_profile_set,
            devices: h
                .devices
                .iter()
                .map(|d| HyprlandDevicePointerInfo {
                    name: d.name.clone(),
                    default_speed: d.default_speed,
                    has_default_speed: d.has_default_speed,
                    sensitivity: d.sensitivity,
                    sensitivity_set: d.sensitivity_set,
                    accel_profile: d.accel_profile.clone(),
                    accel_profile_set: d.accel_profile_set,
                })
                .collect(),
        }),
        outputs: net.outputs.iter().map(net_output_to_ipc).collect(),
    }
}

pub(crate) fn os_settings_to_ipc(
    settings: &OsPointerSettings,
    outputs: &[omniput_backend::ScreenOutput],
) -> PointerSettingsInfo {
    PointerSettingsInfo {
        os: settings.os.clone(),
        windows: settings.windows.as_ref().map(|w| WindowsPointerSettingsInfo {
            speed: w.speed,
            enhance_pointer_precision: w.enhance_pointer_precision,
            threshold1: w.threshold1,
            threshold2: w.threshold2,
        }),
        hyprland: settings
            .hyprland
            .as_ref()
            .map(|h| HyprlandPointerSettingsInfo {
                sensitivity: h.sensitivity.unwrap_or(0.0),
                sensitivity_set: h.sensitivity.is_some(),
                accel_profile: h.accel_profile.clone().unwrap_or_default(),
                accel_profile_set: h.accel_profile.is_some(),
                devices: h
                    .devices
                    .iter()
                    .map(|d| HyprlandDevicePointerInfo {
                        name: d.name.clone(),
                        default_speed: d.default_speed.unwrap_or(0.0),
                        has_default_speed: d.default_speed.is_some(),
                        sensitivity: d.sensitivity.unwrap_or(0.0),
                        sensitivity_set: d.sensitivity.is_some(),
                        accel_profile: d.accel_profile.clone().unwrap_or_default(),
                        accel_profile_set: d.accel_profile.is_some(),
                    })
                    .collect(),
            }),
        outputs: screen_outputs_to_ipc(outputs),
    }
}

pub(crate) fn screen_outputs_to_ipc(
    outputs: &[omniput_backend::ScreenOutput],
) -> Vec<ScreenOutputInfo> {
    outputs
        .iter()
        .map(|o| ScreenOutputInfo {
            name: o.name.clone(),
            x: o.x,
            y: o.y,
            width: o.width,
            height: o.height,
            scale: o.scale,
            dpi: o.dpi,
            primary: o.primary,
        })
        .collect()
}

pub(crate) fn pointer_env_to_ipc(env: &PointerEnvironment) -> PointerSettingsInfo {
    os_settings_to_ipc(&env.settings, &env.outputs)
}

#[cfg(feature = "network")]
pub(crate) fn report_to_net_result(
    session_id: u64,
    report: &PointerMeasureReport,
    settings: &OsPointerSettings,
) -> PointerMeasureResult {
    let verdict = match report.verdict {
        AccelVerdict::NoAcceleration => NetAccelVerdict::NoAcceleration,
        AccelVerdict::AccelerationApplied => NetAccelVerdict::AccelerationApplied,
        AccelVerdict::InsufficientData => NetAccelVerdict::InsufficientData,
    };
    let net_outputs: Vec<NetScreenOutput> =
        report.outputs.iter().map(screen_output_to_net).collect();

    PointerMeasureResult {
        session_id,
        ok: true,
        error: String::new(),
        duration_ms: report.duration_ms,
        total_samples: report.total_samples,
        excluded_clamped_samples: report.excluded_clamped_samples,
        buckets: report
            .buckets
            .iter()
            .map(|b| NetPointerSpeedBucket {
                label: b.label.clone(),
                min_cps: b.min_cps,
                max_cps: b.max_cps.unwrap_or(0.0),
                has_max: b.max_cps.is_some(),
                sample_count: b.sample_count,
                x_samples: b.x_samples,
                y_samples: b.y_samples,
                x_px_per_count: b.x_px_per_count.unwrap_or(0.0),
                has_x_ratio: b.x_px_per_count.is_some(),
                y_px_per_count: b.y_px_per_count.unwrap_or(0.0),
                has_y_ratio: b.y_px_per_count.is_some(),
                overall_px_per_count: b.overall_px_per_count.unwrap_or(0.0),
                has_overall_ratio: b.overall_px_per_count.is_some(),
            })
            .collect(),
        verdict: verdict as i32,
        slow_px_per_count: report.slow_px_per_count.unwrap_or(0.0),
        has_slow_ratio: report.slow_px_per_count.is_some(),
        fast_px_per_count: report.fast_px_per_count.unwrap_or(0.0),
        has_fast_ratio: report.fast_px_per_count.is_some(),
        tolerance_ratio: report.tolerance_ratio,
        outputs: net_outputs,
        settings: Some(os_settings_to_net(settings, &report.outputs)),
    }
}

#[cfg(feature = "network")]
pub(crate) fn net_result_to_ipc_response(
    peer_name: String,
    peer_fingerprint: String,
    res: PointerMeasureResult,
) -> MeasurePointerResponse {
    let verdict = match NetAccelVerdict::try_from(res.verdict) {
        Ok(NetAccelVerdict::NoAcceleration) => IpcAccelVerdict::NoAcceleration,
        Ok(NetAccelVerdict::AccelerationApplied) => IpcAccelVerdict::AccelerationApplied,
        Ok(NetAccelVerdict::InsufficientData) | Ok(NetAccelVerdict::Unspecified) | Err(_) => {
            IpcAccelVerdict::InsufficientData
        }
    };

    MeasurePointerResponse {
        peer_name,
        peer_fingerprint,
        duration_ms: res.duration_ms,
        total_samples: res.total_samples,
        excluded_clamped_samples: res.excluded_clamped_samples,
        buckets: res
            .buckets
            .into_iter()
            .map(|b| PointerSpeedBucket {
                label: b.label,
                min_cps: b.min_cps,
                max_cps: b.max_cps,
                has_max: b.has_max,
                sample_count: b.sample_count,
                x_samples: b.x_samples,
                y_samples: b.y_samples,
                x_px_per_count: b.x_px_per_count,
                has_x_ratio: b.has_x_ratio,
                y_px_per_count: b.y_px_per_count,
                has_y_ratio: b.has_y_ratio,
                overall_px_per_count: b.overall_px_per_count,
                has_overall_ratio: b.has_overall_ratio,
            })
            .collect(),
        verdict: verdict as i32,
        slow_px_per_count: res.slow_px_per_count,
        has_slow_ratio: res.has_slow_ratio,
        fast_px_per_count: res.fast_px_per_count,
        has_fast_ratio: res.has_fast_ratio,
        tolerance_ratio: res.tolerance_ratio,
        outputs: res.outputs.iter().map(net_output_to_ipc).collect(),
        pointer_settings: res.settings.as_ref().map(net_settings_to_ipc),
    }
}
