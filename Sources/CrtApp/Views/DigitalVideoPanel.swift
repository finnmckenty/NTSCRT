import SwiftUI
import CrtCore

/// The Digital video stage: a camera and a real block codec ahead of the
/// NTSC stage — footage recorded digitally, then played out to analog. A
/// format sets every control and the resolution (as the Downscale).
struct DigitalVideoPanel: View {
    @Environment(AppState.self) private var state
    /// Closed while the stage is off, to save room; opens when it's turned on.
    @State private var panelExpanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Twirl(expanded: $panelExpanded)
                Text("Digital video").font(.headline)
                Spacer()
                Toggle("", isOn: Binding(get: { state.digitalEnabled },
                                         set: { on in
                                             state.setDigitalEnabled(on)
                                             if on { panelExpanded = true }
                                         }))
                    .toggleStyle(.switch)
                    .labelsHidden()
                    .help("Record the picture with a digital camera and codec before it goes out as an analog signal. Ready-made formats — webcam, video call, MiniDV and more — are in the toolbar's Preset menu, and also set the Downscale resolution.")
            }
            if panelExpanded {
                Group {
                    ForEach(DigitalParam.Group.allCases, id: \.self) { group in
                        DigitalGroup(group: group)
                    }
                }
                .opacity(state.digitalEnabled ? 1 : 0.4)
                .allowsHitTesting(state.digitalEnabled)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .onAppear { panelExpanded = state.digitalEnabled }
        // Switched on from the Preset menu (or a look): show it.
        .onChange(of: state.digitalEnabled) { _, on in if on { panelExpanded = true } }
    }
}

private struct DigitalGroup: View {
    @Environment(AppState.self) private var state
    let group: DigitalParam.Group
    @State private var expanded = true

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 4) {
                Twirl(expanded: $expanded)
                Text(group.rawValue).font(.callout).bold().lineLimit(1)
                Spacer(minLength: 0)
            }
            .contentShape(Rectangle())
            .onTapGesture {
                var t = Transaction()
                t.disablesAnimations = true
                withTransaction(t) { expanded.toggle() }
            }
            if expanded {
                // Only the controls the chosen codec has.
                ForEach(DigitalParam.all.filter {
                    $0.group == group && $0.applies(to: state.digitalSettings.codec) && !DigitalParam.retired.contains($0.id)
                }) { param in
                    DigitalControl(param: param)
                    if param.id == "bitrate_limit" { OldFixedBitrate() }
                }
            }
        }
        .padding(.leading, 12)
    }
}

/// Looks saved while there was a Fixed bitrate slider still use it, so they
/// keep their picture; this says so, and turns it off.
private struct OldFixedBitrate: View {
    @Environment(AppState.self) private var state

    var body: some View {
        let amount = state.digitalSettings["fixed_bitrate"]
        if amount > 0 {
            VStack(alignment: .leading, spacing: 4) {
                Text("This look uses the old Fixed bitrate, at \(Int((amount * 100).rounded()))%. Bitrate limit replaces it.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Button("Turn it off") { state.clearFixedBitrate() }
                    .controlSize(.small)
            }
            .padding(8)
            .background(RoundedRectangle(cornerRadius: 6).fill(Color.orange.opacity(0.12)))
            .padding(.leading, 12)
        }
    }
}

private struct DigitalControl: View {
    @Environment(AppState.self) private var state
    let param: DigitalParam

    private var value: Binding<Double> {
        Binding(get: { state.digitalSettings[param.id] },
                set: { v in
                    let step = param.step
                    state.setDigitalValue(param.id, step.map { (v / $0).rounded() * $0 } ?? v)
                })
    }

    var body: some View {
        let reason = idleReason
        let idle = reason != nil
        Group {
            switch param.kind {
            case .choice(let names):
                HStack {
                    Text(param.label).font(.callout).lineLimit(1)
                    Spacer()
                    Picker("", selection: Binding(get: { Int(value.wrappedValue.rounded()) },
                                                  set: { value.wrappedValue = Double($0) })) {
                        ForEach(names.indices, id: \.self) { i in Text(names[i]).tag(i) }
                    }
                    .labelsHidden()
                    .fixedSize()
                }

            case .seed:
                HStack {
                    Text(param.label).font(.callout).lineLimit(1)
                    Text("#\(Int(value.wrappedValue.rounded()))").font(.callout).monospacedDigit()
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("New pattern") { value.wrappedValue = value.wrappedValue.rounded() + 1 }
                        .buttonStyle(.borderless)
                }

            case .slider(let min, let max, let percent, let unit):
                VStack(alignment: .leading, spacing: 2) {
                    HStack {
                        Text(param.label).font(.callout).lineLimit(1)
                        Spacer()
                        if percent {
                            NumericField(value: Binding(get: { value.wrappedValue * 100 },
                                                        set: { value.wrappedValue = $0 / 100 }),
                                         range: (min * 100)...(max * 100), width: 56)
                            Text("%").font(.caption).foregroundStyle(.secondary)
                        } else {
                            NumericField(value: value, range: min...max, width: 56)
                            Text(unit).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    // Double-click returns to the Webcam format's value.
                    PropertySlider(value: value, range: min...max, step: param.step, neutral: param.defaultValue)
                    // The limit as a real bitrate, for this picture.
                    if param.id == "bitrate_limit", !idle, let label = state.digitalBitrateLabel {
                        Text(label).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    }
                }
            }
        }
        .disabled(idle)
        .opacity(idle ? 0.45 : 1)
        .padding(.leading, 12)
        .help(reason ?? param.help)
    }

    /// Why the control does nothing right now: it works on another that's at 0.
    private var idleReason: String? {
        let s = state.digitalSettings
        switch param.id {
        case "datamosh" where s["keyframe_interval"] <= 0:
            return "Set a keyframe interval above 0 first — datamoshing throws keyframes away."
        case "low_light_noise" where s["sensor_noise"] <= 0:
            return "Turn up Sensor noise first — this sets how much it grows in the dark."
        case "sharpening_width" where s["sharpening"] <= 0:
            return "Turn up Sharpening first — this sets how wide its halos reach."
        case "dark_outlines" where s["sharpening"] <= 0:
            return "Turn up Sharpening first — this sets how dark its outlines are."
        case "chroma_upsampling" where s.chroma == .full:
            return "Set Color below 4:4:4 first — at full resolution there is nothing to scale back up."
        case "loss_pattern" where s["data_loss"] <= 0:
            return "Turn up Data loss first — this sets where it falls."
        case "concealment" where s["data_loss"] <= 0:
            return "Turn up Data loss first — this sets what shows where data was lost."
        case "rate_buffer" where s["bitrate_limit"] <= 0:
            return "Turn up Bitrate limit first — this sets how many bits it lets the codec borrow."
        case "rate_buffer" where s["keyframe_interval"] <= 0:
            return "Set a keyframe interval above 0 first — with every frame compressed on its own, each gets the same bits and there is nothing to borrow."
        case "mosh_motion" where s["keyframe_interval"] <= 0:
            return "Set a keyframe interval above 0 first — added motion acts on the frames between keyframes."
        case "repeat_motion" where s["keyframe_interval"] <= 0:
            return "Set a keyframe interval above 0 first — only the frames between keyframes carry motion to repeat."
        case "repeat_burn" where s["keyframe_interval"] <= 0 || s["repeat_motion"] <= 0:
            return "Turn up Repeat motion first (it needs a keyframe interval above 0) — this sets what it does to color."
        case "pattern" where s.effective("data_loss") <= 0 && s.effective("bit_errors") <= 0
            && (s["keyframe_interval"] <= 0 || (s.effective("datamosh") <= 0 && s.effective("repeat_motion") <= 0)):
            return "Turn up Data loss, Bit errors, Datamosh or Repeat motion first — this picks where they strike."
        case "exposure_lag" where state.videoSource == nil, "white_balance_lag" where state.videoSource == nil:
            return "Needs a clip — a still picture's light never changes, so there is nothing for the camera to catch up with."
        case "mosh_speed" where s["keyframe_interval"] <= 0 || s["mosh_motion"] < 0.5:
            return "Choose an Added motion first (and a keyframe interval above 0) — this sets its speed."
        default:
            return nil
        }
    }
}
