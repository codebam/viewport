// SPDX-License-Identifier: GPL-3.0-or-later
//
// High dynamic range. Ports src/hdr.c.
//
// Two halves, and both are needed before anything looks right.
//
// The output half is switching the monitor into an HDR mode: BT.2020 primaries
// and the PQ transfer function, which is what the display expects when it
// lights its panel past the SDR range. On its own that makes everything look
// worse — every SDR window is suddenly interpreted as if it were HDR, which
// washes it out.
//
// The client half is colour management: a client says what its content
// actually is, through wp-color-management-v1, and the renderer converts it
// into whatever the output is in. That half is already here, in
// `color_management.rs` and `viewport-vulkan`'s colour pipeline, and it is
// what makes the compositor convert rather than reinterpret.
//
// Smithay's DRM backend has no notion of either connector property, so the
// mode switch is two properties set by hand: `Colorspace`, and a blob holding
// the `hdr_output_metadata` structure the kernel defines. Both go in one
// atomic commit, tested before it is kept — a display that refuses must be
// left showing what it was showing rather than going dark while someone works
// out why.
//
// What this file will not do is guess. The frame it sends is built from the
// struct layout and then read back through the same layout, and a frame that
// does not read back as the one meant to be sent — an undefined curve code, a
// metadata type the kernel does not define, a luminance range that runs
// backwards — is refused rather than committed. A display handed a frame
// nothing defines shows whatever it likes, which is black, and nothing in the
// log says why; staying in SDR is the failure a person can see and switch off.
//
// And once the commit returns, the connector is read back rather than believed:
// a return code says the kernel took the request, not that the connector ended
// up holding it. A driver is free to resolve a property to something else, and
// a later modeset rebuilds connector state from what the compositor passes to
// it — neither of which the return code knows anything about. The caller
// records the output as HDR on the strength of this function returning `Ok`,
// and every client and the shell are told the same, so the state has to be the
// one the connector actually states.

use smithay::reexports::drm::control::atomic::AtomicModeReq;
use smithay::reexports::drm::control::{
    connector, property, AtomicCommitFlags, Device as ControlDevice,
};
use viewport_vulkan::color::{Description, Primaries, TransferFunction};

/// What an output driven in HDR is drawn in: BT.2020 primaries and the PQ
/// transfer function, at the 203 cd/m² the SDR range is defined against.
///
/// One definition because it is stated in two places — `state::output_controls`
/// records the switch, and `udev::render` sets the description the frame is
/// drawn with from that record. Two copies of the literal drifted apart in
/// silence, and either one alone converts a screen into the wrong space.
pub const HDR_DESCRIPTION: Description = Description {
    primaries: Primaries::BT2020,
    transfer: TransferFunction::Pq,
    reference_luminance: 203.0,
};

/// `struct hdr_output_metadata` as the kernel reads it, with the
/// `hdr_metadata_infoframe` it contains. From `include/uapi/drm/drm_mode.h`.
///
/// Laid out by hand rather than derived: the kernel reads these bytes
/// directly, so the field order and the padding are the interface.
/// A chromaticity coordinate, in units of 0.00002.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Coordinate {
    x: u16,
    y: u16,
}

/// `struct hdr_metadata_infoframe`.
///
/// The primaries are x and y interleaved per colour, not three x values
/// followed by three y values. Both layouts are the same number of bytes, so
/// getting it wrong costs nothing until someone fills them in and the display
/// is handed a green primary where it expected a red one.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HdrMetadataInfoframe {
    /// Electro-optical transfer function. 2 is SMPTE ST 2084, which is PQ.
    eotf: u8,
    /// Zero: static metadata, type 1.
    metadata_type: u8,

    /// The mastering display's primaries and white point. Left at zero, which
    /// means unset — the display's own capabilities are then used rather than
    /// numbers this compositor would be inventing.
    display_primaries: [Coordinate; 3],
    white_point: Coordinate,
    max_display_mastering_luminance: u16,
    min_display_mastering_luminance: u16,
    max_cll: u16,
    max_fall: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HdrOutputMetadata {
    /// Zero: the only type the kernel defines.
    metadata_type: u32,
    /// A union in the kernel, with one member.
    hdmi_metadata_type1: HdrMetadataInfoframe,
}

/// The size of the metadata structure exactly as the kernel reads it.
const FRAME_BYTES: usize = std::mem::size_of::<HdrOutputMetadata>();

/// The `min_display_mastering_luminance` field counts ten-thousandths of a
/// cd/m²: 0xFFFF is 6.5535 cd/m², and nothing darker can be stated in it.
///
/// The other three luminance fields count whole cd/m² and need no scaling.
const MIN_LUMINANCE_UNITS_PER_CDM2: f32 = 10_000.0;

/// The transfer functions a static metadata descriptor may name, CTA-861-G
/// table 30.
///
/// Four codes, and nothing above them. A display handed a reserved code has no
/// defined picture for it, and no driver on the way refuses one: the byte is
/// copied into the infoframe and lands on the panel. That is the black screen
/// this list exists to keep off a monitor, and the reason a code is validated
/// rather than trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Eotf {
    /// 0: traditional gamma, the SDR curve.
    TraditionalSdr,
    /// 1: traditional gamma, HDR.
    TraditionalHdr,
    /// 2: SMPTE ST 2084, the PQ curve.
    Pq,
    /// 3: hybrid log-gamma.
    Hlg,
}

impl Eotf {
    /// Every code the descriptor is defined to carry, in wire order.
    const ALL: [Self; 4] = [
        Self::TraditionalSdr,
        Self::TraditionalHdr,
        Self::Pq,
        Self::Hlg,
    ];

    /// The byte this curve occupies in the descriptor.
    const fn code(self) -> u8 {
        match self {
            Self::TraditionalSdr => 0,
            Self::TraditionalHdr => 1,
            Self::Pq => 2,
            Self::Hlg => 3,
        }
    }

    /// The curve a code names, or `None` for the reserved ones.
    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|eotf| eotf.code() == code)
    }
}

/// A luminance in cd/m² as the 16-bit field that carries it, at `scale` units
/// per cd/m².
///
/// Clamped at both ends rather than rejected: zero means unset, and a negative
/// luminance has no meaning in any of these fields, so both are sent as unset
/// instead of wrapping round to a number near the top of the field. Rounding is
/// to nearest, so a value under half a unit does not read as one. A NaN has no
/// reading a display can act on at all, and is sent as unset.
fn encode_luminance(value: f32, units_per_cdm2: f32) -> u16 {
    if value.is_nan() {
        return 0;
    }
    (value * units_per_cdm2)
        .clamp(0.0, f32::from(u16::MAX))
        .round() as u16
}

/// Whether a mastering display's luminance range can be sent as it stands, in
/// cd/m².
///
/// Zero or less is unset, which is what this compositor sends: no range is
/// claimed and the display's own numbers are used. A frame naming both ends must
/// not claim its brightest point is darker than its darkest — a range with no
/// picture in it — and swapping the two would answer it with a frame the display
/// is free to read however it likes.
fn luminance_range_is_sane(min_cdm2: f32, max_cdm2: f32) -> bool {
    if min_cdm2 <= 0.0 || max_cdm2 <= 0.0 {
        return true;
    }
    min_cdm2 <= max_cdm2
}

/// One little-endian 16-bit field of the infoframe.
///
/// `drm_mode.h` means these types to be read as host values on the wire the
/// kernel copies them out on, and everything here is little-endian for the same
/// reason the kernel's own constants are: the bytes are handed on unchanged.
fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

/// The static metadata an HDR infoframe carries, in the units a person would
/// state it in rather than the ones the kernel reads.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Metadata {
    /// The curve the stream is encoded with.
    eotf: Eotf,
    /// The darkest the mastering display goes, in cd/m². Zero: unset.
    min_luminance: f32,
    /// The brightest the mastering display goes, in cd/m². Zero: unset.
    max_luminance: f32,
    /// The brightest single pixel in the content, in cd/m². Zero: unset.
    max_cll: f32,
    /// The brightest frame average in the content, in cd/m². Zero: unset.
    max_fall: f32,
}

impl Metadata {
    /// The bytes the kernel reads for this frame, or `None` when the frame
    /// describes a range that runs backwards and cannot be sent.
    ///
    /// Written field by field into a zeroed buffer rather than by pointing at
    /// the struct above. The struct has two bytes of trailing padding — 30
    /// bytes of fields rounded up to 32 by the outer u32's alignment — and
    /// padding is uninitialised memory that Rust makes no promise about.
    /// Copying it into a blob hands the kernel two bytes of whatever was on the
    /// stack, and reading it back is undefined behaviour proper: the layout test
    /// did exactly that, and once the optimiser could see across it the test
    /// process died on an illegal instruction rather than failing.
    ///
    /// Everything not written is left zero: the descriptor type that follows
    /// the curve, and the primaries, white point and luminances that a frame
    /// naming no range leaves unset.
    fn encode(&self) -> Option<[u8; FRAME_BYTES]> {
        // Refused before the fields clamp anything. A floor past the top of its
        // field clamps down to 6.5535 cd/m², which would hide a backwards range
        // behind a frame nobody asked for.
        if !luminance_range_is_sane(self.min_luminance, self.max_luminance) {
            return None;
        }

        let max = encode_luminance(self.max_luminance, 1.0);
        let min = encode_luminance(self.min_luminance, MIN_LUMINANCE_UNITS_PER_CDM2);
        // And the same question again on what the two fields will carry:
        // rounding goes to nearest in ten-thousandths for one end and in whole
        // cd/m² for the other, so it is not order-preserving to the bit.
        if !luminance_range_is_sane(
            f32::from(min) / MIN_LUMINANCE_UNITS_PER_CDM2,
            f32::from(max),
        ) {
            return None;
        }

        let base = std::mem::offset_of!(HdrOutputMetadata, hdmi_metadata_type1);
        let field = |offset: usize| base + offset;

        let mut bytes = [0u8; FRAME_BYTES];
        bytes[field(std::mem::offset_of!(HdrMetadataInfoframe, eotf))] = self.eotf.code();
        put_u16(
            &mut bytes,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                max_display_mastering_luminance
            )),
            max,
        );
        put_u16(
            &mut bytes,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                min_display_mastering_luminance
            )),
            min,
        );
        put_u16(
            &mut bytes,
            field(std::mem::offset_of!(HdrMetadataInfoframe, max_cll)),
            encode_luminance(self.max_cll, 1.0),
        );
        put_u16(
            &mut bytes,
            field(std::mem::offset_of!(HdrMetadataInfoframe, max_fall)),
            encode_luminance(self.max_fall, 1.0),
        );
        Some(bytes)
    }

    /// The frame these bytes state, or `None` when they do not state one.
    ///
    /// Five ways to fail, and each is a frame the display would have to read by
    /// its own rules: the wrong size, a metadata type the kernel does not define
    /// (either the outer one or the static descriptor after it), a transfer
    /// function code nothing defines, and a luminance range that runs backwards.
    /// `None` is what keeps such a frame off a panel; the alternative is a
    /// monitor showing black with nothing anywhere to say why.
    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != FRAME_BYTES {
            return None;
        }
        // The outer type is the leading u32, and zero is the only one the kernel
        // defines.
        if u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) != 0 {
            return None;
        }

        let base = std::mem::offset_of!(HdrOutputMetadata, hdmi_metadata_type1);
        let field = |offset: usize| base + offset;

        // Static metadata descriptor type 1, whose id is zero.
        if bytes[field(std::mem::offset_of!(HdrMetadataInfoframe, metadata_type))] != 0 {
            return None;
        }
        let eotf = Eotf::from_code(bytes[field(std::mem::offset_of!(HdrMetadataInfoframe, eotf))])?;

        let max = read_u16(
            bytes,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                max_display_mastering_luminance
            )),
        );
        let min = read_u16(
            bytes,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                min_display_mastering_luminance
            )),
        );
        let max = f32::from(max);
        let min = f32::from(min) / MIN_LUMINANCE_UNITS_PER_CDM2;
        if !luminance_range_is_sane(min, max) {
            return None;
        }

        Some(Self {
            eotf,
            max_luminance: max,
            min_luminance: min,
            max_cll: f32::from(read_u16(
                bytes,
                field(std::mem::offset_of!(HdrMetadataInfoframe, max_cll)),
            )),
            max_fall: f32::from(read_u16(
                bytes,
                field(std::mem::offset_of!(HdrMetadataInfoframe, max_fall)),
            )),
        })
    }
}

/// The frame this compositor sends when it switches a display into HDR: the PQ
/// curve, and nothing invented about the panel.
///
/// The primaries, white point and luminances stay unset — zero — so the display
/// uses its own capabilities rather than numbers read from an EDID this
/// compositor does not parse. That is also why a range that runs backwards
/// cannot arise from here: there is no range.
fn own_metadata() -> Metadata {
    Metadata {
        eotf: Eotf::Pq,
        min_luminance: 0.0,
        max_luminance: 0.0,
        max_cll: 0.0,
        max_fall: 0.0,
    }
}

/// The metadata the display is handed when HDR is on, as the kernel reads it, or
/// `None` when the frame this file means to send does not survive its own
/// validation.
///
/// Read back before it is trusted. The writer and the reader are both written
/// against the kernel's struct by hand, because the field offsets are the
/// interface, and a writer that has drifted from the reader hands the display a
/// frame nobody defined — a black screen with nothing in the log to say why.
/// Thirty-two bytes per switch is not a price worth thinking about.
fn hdr_metadata_bytes() -> Option<[u8; FRAME_BYTES]> {
    let frame = own_metadata();
    let bytes = frame.encode()?;
    (Metadata::decode(&bytes)? == frame).then_some(bytes)
}

/// A connector property by name, with its current value.
fn find_property(
    device: &impl ControlDevice,
    connector: connector::Handle,
    name: &str,
) -> Option<(property::Handle, property::ValueType, property::RawValue)> {
    let props = device.get_properties(connector).ok()?;
    for (handle, value) in props.iter() {
        let Ok(info) = device.get_property(*handle) else {
            continue;
        };
        // Compared only when the name reads as UTF-8, and the scan carries on
        // when it does not: a driver may put whatever bytes it likes in a
        // property name, and letting one unreadable name return from this
        // whole function hid every property listed after it — including
        // Colorspace and HDR_OUTPUT_METADATA, so a capable display reported
        // no HDR at all. Same rule `non_desktop` in udev.rs is written by:
        // a property that cannot be read is skipped, not fatal.
        if info.name().to_str().is_ok_and(|n| n == name) {
            return Some((*handle, info.value_type(), *value));
        }
    }
    None
}

/// A connector property, as the decisions in this file read one.
///
/// `find_property` hands back the driver's `ValueType`, whose enum contents
/// only an ioctl can build (`EnumValues`' fields belong to the drm crate), so
/// the variants are named once, here, and everything above works on names and
/// handles. That is also what lets the decisions below run against a fixture.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Prop {
    /// The property's own handle, which a commit names.
    handle: property::Handle,
    /// Its value as the connector holds it now.
    value: property::RawValue,
    /// Name and value of each variant, for an enum property. Empty for any
    /// other type, whose values are not a choice between names.
    variants: Vec<(String, property::RawValue)>,
}

impl Prop {
    /// The value of the variant with this name, or `None` when the property
    /// does not offer it.
    ///
    /// Enum values are not fixed across drivers, so the name is what has to be
    /// matched — hardcoding a number works on one kernel and picks something
    /// else on the next.
    fn variant(&self, want: &str) -> Option<property::RawValue> {
        self.variants
            .iter()
            .find(|(name, _)| name == want)
            .map(|(_, value)| *value)
    }
}

/// Everything these decisions ask of the card a connector is on.
///
/// Split out because a `ControlDevice` cannot stand in for a card: `Info` and
/// `EnumValues` are built by the drm crate from an ioctl and by nothing else,
/// so the connector path — what a display offers, what is committed, what is
/// read back — had no way to run where the tests could see it. `Connector` is
/// the card in the compositor; the tests' `Fixture` is the same interface with
/// no kernel behind it.
trait Card {
    /// A connector property by name, as it stands now.
    fn property(&self, name: &str) -> Option<Prop>;

    /// Create the blob holding a frame, and hand back its id.
    fn create_blob(&self, frame: &[u8; FRAME_BYTES]) -> anyhow::Result<u64>;

    /// The bytes behind a blob the connector holds.
    fn blob(&self, id: property::RawValue) -> anyhow::Result<Vec<u8>>;

    /// Destroy a blob this file created.
    fn destroy_blob(&self, id: u64);

    /// Commit these property assignments under these flags.
    fn commit(
        &self,
        flags: AtomicCommitFlags,
        assignments: &[(property::Handle, property::RawValue)],
    ) -> anyhow::Result<()>;
}

/// The card in the compositor, through one of its connectors.
struct Connector<'a, D> {
    device: &'a D,
    connector: connector::Handle,
}

impl<D: ControlDevice> Card for Connector<'_, D> {
    fn property(&self, name: &str) -> Option<Prop> {
        let (handle, value_type, value) = find_property(self.device, self.connector, name)?;
        let mut variants = Vec::new();
        if let property::ValueType::Enum(values) = value_type {
            let (raw, named) = values.values();
            variants.extend(raw.iter().zip(named.iter()).filter_map(|(value, entry)| {
                entry
                    .name()
                    .to_str()
                    .ok()
                    .map(|name| (name.to_owned(), *value))
            }));
        }
        Some(Prop {
            handle,
            value,
            variants,
        })
    }

    fn create_blob(&self, frame: &[u8; FRAME_BYTES]) -> anyhow::Result<u64> {
        match self.device.create_property_blob(frame) {
            Ok(property::Value::Blob(id)) => Ok(id),
            Ok(_) => anyhow::bail!("the kernel returned something that is not a blob"),
            Err(e) => anyhow::bail!("creating the HDR metadata blob: {e}"),
        }
    }

    fn blob(&self, id: property::RawValue) -> anyhow::Result<Vec<u8>> {
        self.device
            .get_property_blob(id)
            .map_err(|e| anyhow::anyhow!("reading the HDR metadata back: {e}"))
    }

    fn destroy_blob(&self, id: u64) {
        // The blob is the kernel's now if the commit landed, and ours to drop if
        // it did not; destroying it after a successful commit is correct either
        // way, because the kernel holds its own reference.
        let _ = self.device.destroy_property_blob(id);
    }

    fn commit(
        &self,
        flags: AtomicCommitFlags,
        assignments: &[(property::Handle, property::RawValue)],
    ) -> anyhow::Result<()> {
        let mut request = AtomicModeReq::new();
        for (property, value) in assignments {
            request.add_raw_property(self.connector.into(), *property, *value);
        }
        // The reason is named by the caller, which knows whether HDR was being
        // entered or left; this only carries the kernel's refusal.
        self.device
            .atomic_commit(flags, request)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// The connector's state as the kernel holds it now, rather than as it was
/// asked to be.
struct Current {
    /// The `Colorspace` property as the connector states it, variants and all,
    /// so a variant's value is resolved against the same driver that resolved
    /// the one that was written.
    colorspace: Prop,
    /// The `HDR_OUTPUT_METADATA` slot: zero cleared, anything else a blob.
    metadata: property::RawValue,
    /// The bytes behind it, or `None` when the slot is cleared or could not be
    /// read.
    frame: Option<Vec<u8>>,
}

/// Read the two connector properties back from the card.
///
/// Both have to be there: without them the connector cannot state either half
/// of an HDR switch, and a state it cannot state is one this compositor must
/// not record. A missing property is reported rather than treated as "off",
/// because the difference between a connector that says SDR and one that says
/// nothing is the difference between a screen a person can fix and one that is
/// lying to everything downstream.
fn read_back(card: &impl Card) -> anyhow::Result<Current> {
    let Some(colorspace) = card.property("Colorspace") else {
        anyhow::bail!("the connector no longer lists a Colorspace property");
    };
    let Some(metadata) = card.property("HDR_OUTPUT_METADATA") else {
        anyhow::bail!("the connector no longer lists an HDR_OUTPUT_METADATA property");
    };
    // Zero is the cleared slot; anything else is a blob the connector holds.
    // Reading it is what turns "a blob is set" into "the frame it states",
    // which is the only form a driver's own bytes can be compared in.
    let frame = if metadata.value == 0 {
        None
    } else {
        Some(card.blob(metadata.value)?)
    };
    Ok(Current {
        colorspace,
        metadata: metadata.value,
        frame,
    })
}

/// Why the connector's read-back state is not the one that was committed, or
/// `None` when it is.
///
/// Cut out of the read-back so it can be pinned without a display: the read is
/// one `ioctl`, and what it means is this. The frame is compared through the
/// decoder it was built with rather than byte for byte, because what the panel
/// acts on is the frame the bytes state — the primaries this compositor leaves
/// unset are zeros a driver is free not to carry.
fn committed_mismatch(
    wanted_colorspace: property::RawValue,
    read_colorspace: property::RawValue,
    wanted_frame: Option<[u8; FRAME_BYTES]>,
    read_metadata: property::RawValue,
    read_frame: Option<&[u8]>,
) -> Option<&'static str> {
    if read_colorspace != wanted_colorspace {
        return Some("the Colorspace property reads back as another value");
    }
    match wanted_frame {
        // Entering HDR hands the connector a blob. An empty slot is the driver
        // having dropped what it was given: the panel is in SDR while the
        // caller is about to record it as HDR and tell every client so.
        Some(frame) => {
            if read_metadata == 0 {
                return Some("the HDR metadata slot reads back empty");
            }
            let Some(read) = read_frame else {
                return Some("the HDR metadata blob could not be read back");
            };
            if Metadata::decode(read) != Metadata::decode(&frame) {
                return Some("the HDR metadata blob reads back as another frame");
            }
        }
        // Leaving HDR clears the slot. A blob still in it is the same lie the
        // other way round: a screen recorded as SDR that is still being fed a
        // PQ frame.
        None => {
            if read_metadata != 0 {
                return Some("the HDR metadata slot reads back with a blob still in it");
            }
        }
    }
    None
}

/// Whether the connector states the request right now, read from the kernel.
///
/// An output's own HDR flag is this compositor's memory of what it did, and it
/// is what makes a repeated request free. But a modeset rebuilds connector
/// state from what the compositor hands it, and a driver may resolve a property
/// to something else, so that memory can outlive the state it describes — and a
/// request for the state it already claims then skips itself forever. Asking
/// the connector is what lets such a screen be put back.
///
/// Leaving HDR is judged by the metadata slot alone: that is the thing this
/// compositor sets, and a display that was never in HDR may well name its own
/// default colorspace rather than `Default`.
pub fn states(device: &impl ControlDevice, connector: connector::Handle, enabled: bool) -> bool {
    states_on(&Connector { device, connector }, enabled)
}

/// `states`, against whatever answers for the card.
fn states_on(card: &impl Card, enabled: bool) -> bool {
    let Ok(now) = read_back(card) else {
        return false;
    };
    if !enabled {
        return now.metadata == 0;
    }
    let Some(want) = now.colorspace.variant("BT2020_RGB") else {
        return false;
    };
    let Some(frame) = hdr_metadata_bytes() else {
        return false;
    };
    committed_mismatch(
        want,
        now.colorspace.value,
        Some(frame),
        now.metadata,
        now.frame.as_deref(),
    )
    .is_none()
}

/// Whether this connector can be driven in HDR at all.
///
/// Both properties have to exist. A display with `Colorspace` and no
/// `HDR_OUTPUT_METADATA` would take the primaries and none of the curve, which
/// is worse than staying in SDR.
pub fn capable(device: &impl ControlDevice, connector: connector::Handle) -> bool {
    capable_on(&Connector { device, connector })
}

/// `capable`, against whatever answers for the card.
fn capable_on(card: &impl Card) -> bool {
    let Some(colorspace) = card.property("Colorspace") else {
        return false;
    };
    if card.property("HDR_OUTPUT_METADATA").is_none() {
        return false;
    }
    // And it has to offer the BT.2020 variant, not merely have the property.
    colorspace.variant("BT2020_RGB").is_some()
}

/// Whether this connector is in HDR now: its `Colorspace` names the BT.2020
/// variant this file switches to.
///
/// Asked of the connector rather than remembered, because what was committed is
/// not what the panel necessarily holds. A VT switch and a GPU reset both hand
/// every connector back at its reset state — `Colorspace` back to its default
/// and `HDR_OUTPUT_METADATA` cleared, in the same pass that resets the gamma
/// ramps — so an answer recorded before either is wrong after it, and a
/// compositor that goes on believing it draws an SDR panel as though it were
/// lit in PQ while telling every client and the shell the screen is in HDR.
///
/// `false` when the property cannot be read, which is the answer that leaves
/// the panel alone: an unknown state is not one to switch out of blindly.
pub fn enabled(device: &impl ControlDevice, connector: connector::Handle) -> bool {
    enabled_on(&Connector { device, connector })
}

/// `enabled`, against whatever answers for the card.
fn enabled_on(card: &impl Card) -> bool {
    let Some(colorspace) = card.property("Colorspace") else {
        return false;
    };
    colorspace
        .variant("BT2020_RGB")
        .is_some_and(|hdr| colorspace.value == hdr)
}

/// The colorspace to name and the frame to send for a request to be in or out
/// of HDR.
///
/// A request to enter HDR for which no frame can be stated falls back to the
/// SDR pair — the `Default` colorspace and no metadata — rather than being
/// committed as HDR with a curve nothing defines, which is a black screen with
/// no error anywhere. Cut out of the commit so the fallback can be pinned
/// without a display.
fn request(
    enabled: bool,
    frame: Option<[u8; FRAME_BYTES]>,
) -> (&'static str, Option<[u8; FRAME_BYTES]>) {
    match frame {
        Some(bytes) if enabled => ("BT2020_RGB", Some(bytes)),
        _ => ("Default", None),
    }
}

/// What `properties_on` hands back: the property handles, the values that go
/// with them — the metadata slot still zero, for the caller's blob — and the
/// frame to place in that blob, or `None` to leave it cleared.
type Request = (
    Vec<property::Handle>,
    Vec<property::RawValue>,
    Option<[u8; FRAME_BYTES]>,
);

/// What to commit for an HDR change, or `None` if this connector cannot.
///
/// Returns the property handles and values rather than committing, so the
/// caller can put them in the same atomic commit as everything else — and so
/// this is testable without a display. The frame that belongs in the metadata
/// slot comes back with them: the caller creates the blob for it, or leaves the
/// slot cleared when there is no frame. Against whatever answers for the card,
/// which is what the tests drive.
fn properties_on(card: &impl Card, enabled: bool) -> Option<Request> {
    let colorspace = card.property("Colorspace")?;
    let metadata = card.property("HDR_OUTPUT_METADATA")?;

    // Leaving HDR names the default rather than sRGB: that hands the output
    // back to whatever its default is, which is not necessarily sRGB and is
    // not this compositor's to decide (`src/hdr.c:124`). It needs no frame
    // either — the metadata slot is cleared — so none is built.
    let frame = if enabled { hdr_metadata_bytes() } else { None };
    let (want, frame) = request(enabled, frame);
    let colorspace_value = colorspace.variant(want)?;

    Some((
        vec![colorspace.handle, metadata.handle],
        vec![colorspace_value, 0],
        frame,
    ))
}

/// Switch a connector into or out of HDR.
///
/// One atomic commit carrying both properties, tested before it is kept: a
/// display that refuses must be left showing what it was showing rather than
/// going dark while someone works out why (`src/hdr.c:145`). And read back
/// afterwards, because a commit the kernel accepted is not a connector holding
/// it: `Ok` is what the caller records the output as HDR on.
pub fn set(
    device: &impl ControlDevice,
    connector: connector::Handle,
    enabled: bool,
) -> anyhow::Result<()> {
    set_on(&Connector { device, connector }, enabled)
}

/// `set`, against whatever answers for the card.
///
/// Both commits, the blob's lifetime and the read-back are here rather than
/// behind the device, so what a switch actually does is exercised by the tests
/// instead of only being checked against the source.
fn set_on(card: &impl Card, enabled: bool) -> anyhow::Result<()> {
    let Some((handles, values, frame)) = properties_on(card, enabled) else {
        anyhow::bail!("this display has no Colorspace or HDR_OUTPUT_METADATA property");
    };

    // A request to enter HDR that came back with no frame to send would commit
    // the SDR pair and report success, and the caller records the output as HDR
    // on the strength of that — a screen in SDR that every client is then told
    // is HDR. Refuse instead: the display is left showing what it was showing,
    // which is the only thing "falls back to SDR" can mean here.
    if enabled && frame.is_none() {
        anyhow::bail!(
            "the HDR metadata frame this compositor sends does not read back as the frame it \
             means to send, so the output stays in SDR"
        );
    }

    // Zero clears the metadata, which is what leaving HDR wants.
    let blob = match frame {
        Some(bytes) => Some(card.create_blob(&bytes)?),
        None => None,
    };

    let assignments = [(handles[0], values[0]), (handles[1], blob.unwrap_or(0))];

    // Tested first, and only committed if the test passed. A change the
    // hardware will not take must leave the monitor alone.
    let result = card
        .commit(
            AtomicCommitFlags::TEST_ONLY | AtomicCommitFlags::ALLOW_MODESET,
            &assignments,
        )
        .and_then(|()| card.commit(AtomicCommitFlags::ALLOW_MODESET, &assignments));

    // And then read back what the connector states. The return code says the
    // kernel took the request; it does not say the connector is holding it. A
    // driver may resolve a property to something else, and a blob it dropped
    // leaves the panel in SDR while this function reports HDR — which the
    // caller records, and every client and the shell are told. Only a
    // successful commit is read: a refused one leaves the connector showing
    // what it was showing, which is the state that is correct.
    let committed = match result {
        Ok(()) => match read_back(card) {
            Ok(now) => match committed_mismatch(
                values[0],
                now.colorspace.value,
                frame,
                now.metadata,
                now.frame.as_deref(),
            ) {
                Some(why) => Err(anyhow::anyhow!(
                    "the display did not end up in the state it was committed to: {why}"
                )),
                None => Ok(()),
            },
            Err(e) => Err(e),
        },
        Err(e) if enabled => Err(anyhow::anyhow!("the display refused HDR: {e}")),
        Err(e) => Err(anyhow::anyhow!("the display refused to leave HDR: {e}")),
    };

    // The blob is the kernel's now if the commit landed, and ours to drop if
    // it did not; destroying it after a successful commit is correct either
    // way, because the kernel holds its own reference.
    if let Some(id) = blob {
        card.destroy_blob(id);
    }

    committed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the infoframe starts inside the blob, and where a field sits
    /// inside the infoframe. Named once so the tests below read as offsets
    /// rather than as bare numbers.
    fn field(offset: usize) -> usize {
        std::mem::offset_of!(HdrOutputMetadata, hdmi_metadata_type1) + offset
    }

    fn eotf_at(bytes: &[u8]) -> u8 {
        bytes[field(std::mem::offset_of!(HdrMetadataInfoframe, eotf))]
    }

    fn descriptor_at(bytes: &[u8]) -> u8 {
        bytes[field(std::mem::offset_of!(HdrMetadataInfoframe, metadata_type))]
    }

    fn max_luminance_at(bytes: &[u8]) -> u16 {
        read_u16(
            bytes,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                max_display_mastering_luminance
            )),
        )
    }

    fn min_luminance_at(bytes: &[u8]) -> u16 {
        read_u16(
            bytes,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                min_display_mastering_luminance
            )),
        )
    }

    #[test]
    fn the_metadata_blob_is_the_size_the_kernel_expects() {
        // The kernel reads these bytes directly. A struct that is the wrong
        // size is refused; one that is the right size with the fields in the
        // wrong order is not — it is simply believed.
        //
        // 4 for the outer type, then the infoframe: two bytes of eotf and
        // descriptor, six coordinates of four bytes, and four luminance
        // fields — 30, rounded to 32 by the u32's alignment.
        assert_eq!(std::mem::size_of::<HdrMetadataInfoframe>(), 26);
        assert_eq!(std::mem::size_of::<HdrOutputMetadata>(), 32);
        assert_eq!(FRAME_BYTES, 32);
    }

    #[test]
    fn the_blob_asks_for_pq_and_leaves_the_rest_unset() {
        let bytes = hdr_metadata_bytes().expect("the frame this file sends reads back");
        assert_eq!(bytes.len(), FRAME_BYTES);
        // metadata_type is the first u32 and must be zero: it is the only type
        // the kernel defines.
        assert_eq!(&bytes[0..4], &[0, 0, 0, 0]);
        // Then eotf, which is 2 for ST 2084, and the static metadata
        // descriptor type, which is 0.
        assert_eq!(eotf_at(&bytes), 2);
        assert_eq!(eotf_at(&bytes), Eotf::Pq.code());
        assert_eq!(descriptor_at(&bytes), 0);
        // Everything after is the mastering display's own numbers, left unset
        // so the display's capabilities are used rather than invented ones.
        assert!(
            bytes[field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                display_primaries
            ))..]
                .iter()
                .all(|b| *b == 0),
            "luminance was invented"
        );
    }

    #[test]
    fn the_hdr_description_is_bt2020_pq() {
        // The description both call sites draw through: the switch recorded in
        // `state::output_controls`, and the frame `udev::render` sets it at.
        // Pinned here so a change to it is a decision rather than one call site
        // drifting away from the other in silence.
        assert_eq!(HDR_DESCRIPTION.primaries, Primaries::BT2020);
        assert_eq!(HDR_DESCRIPTION.transfer, TransferFunction::Pq);
        // PQ is absolute and carries its own luminance, so the reference is
        // only ever the SDR default's: the two descriptions differ in the space
        // they name and nothing else.
        assert!(HDR_DESCRIPTION.transfer.is_absolute());
        assert_eq!(
            HDR_DESCRIPTION.reference_luminance,
            Description::default().reference_luminance
        );
        assert_ne!(HDR_DESCRIPTION, Description::default());
    }

    #[test]
    fn every_advertised_transfer_function_round_trips() {
        // The descriptor's `eotf` field is CTA-861-G table 30: four codes, and
        // everything above them reserved. A code the writer names has to be a
        // code the reader names back, or a frame this file sends is a frame it
        // would refuse — and one it would not, which is worse, because the
        // panel then reads a curve nothing defines.
        assert_eq!(Eotf::ALL.map(Eotf::code), [0, 1, 2, 3]);
        for eotf in Eotf::ALL {
            assert_eq!(Eotf::from_code(eotf.code()), Some(eotf), "{eotf:?}");
        }
        // Reserved codes are not curves, and none of them may be believed.
        for code in [4u8, 5, 0x7f, 0xfe, 0xff] {
            assert_eq!(Eotf::from_code(code), None, "code {code} is not a curve");
        }
    }

    #[test]
    fn malformed_metadata_is_refused_rather_than_sent() {
        // Every way the bytes can stop stating a frame, which is the whole of
        // what keeps one off a panel: the display has no fallback of its own
        // for a curve or a descriptor it does not know.
        let good = hdr_metadata_bytes().expect("the frame this file sends reads back");
        assert!(Metadata::decode(&good).is_some());

        // A blob of the wrong size is refused by the kernel, so a frame of the
        // wrong size is not one this file should be building at all.
        assert_eq!(
            Metadata::decode(&good[..FRAME_BYTES - 1]),
            None,
            "a byte short"
        );
        let mut longer = good.to_vec();
        longer.push(0);
        assert_eq!(Metadata::decode(&longer), None, "a byte long");

        // An outer metadata type the kernel does not define is the kernel's
        // own refusal, and the inner descriptor id is the display's.
        let mut typed = good;
        typed[0] = 1;
        assert_eq!(Metadata::decode(&typed), None, "an unknown metadata type");

        let mut described = good;
        described[field(std::mem::offset_of!(HdrMetadataInfoframe, metadata_type))] = 1;
        assert_eq!(
            Metadata::decode(&described),
            None,
            "an unknown descriptor id"
        );

        // A reserved curve code.
        let mut curved = good;
        curved[field(std::mem::offset_of!(HdrMetadataInfoframe, eotf))] = 4;
        assert_eq!(Metadata::decode(&curved), None, "a reserved curve code");

        // A range that runs backwards, which is a picture with no range in it.
        // The ceiling is coded in whole cd/m², so an inverted pair has to fit
        // under the floor's own top of 6.5535 cd/m² — 4 cd/m² over a 5 cd/m²
        // floor.
        let mut inverted = good;
        put_u16(
            &mut inverted,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                max_display_mastering_luminance
            )),
            4,
        );
        put_u16(
            &mut inverted,
            field(std::mem::offset_of!(
                HdrMetadataInfoframe,
                min_display_mastering_luminance
            )),
            50_000,
        );
        assert_eq!(Metadata::decode(&inverted), None, "an inverted range");
    }

    #[test]
    fn the_frame_this_file_sends_is_the_frame_it_means_to_send() {
        let frame = Metadata::decode(&hdr_metadata_bytes().expect("it reads back"))
            .expect("the frame decodes");
        assert_eq!(frame, own_metadata());
        assert_eq!(frame.eotf, Eotf::Pq);
        assert_eq!(frame.min_luminance, 0.0);
        assert_eq!(frame.max_luminance, 0.0);
    }

    #[test]
    fn luminance_clamps_at_both_ends() {
        // Nothing darker than zero can be stated, and a negative luminance is
        // sent as unset rather than wrapped round to a number near the top.
        assert_eq!(encode_luminance(-1.0, 1.0), 0);
        assert_eq!(
            encode_luminance(-0.5, MIN_LUMINANCE_UNITS_PER_CDM2),
            0,
            "a negative minimum"
        );
        assert_eq!(encode_luminance(0.0, 1.0), 0);
        // The field's own top, and everything past it.
        assert_eq!(encode_luminance(65_535.0, 1.0), u16::MAX);
        assert_eq!(encode_luminance(70_000.0, 1.0), u16::MAX);
        assert_eq!(encode_luminance(f32::INFINITY, 1.0), u16::MAX);
        assert_eq!(encode_luminance(f32::NEG_INFINITY, 1.0), 0);
        // A NaN has no reading a display can act on, so it is sent as unset.
        assert_eq!(encode_luminance(f32::NAN, 1.0), 0);
        // The minimum rides in ten-thousandths of a cd/m², so its top is
        // 6.5535 cd/m² and anything brighter clamps onto the same value.
        assert_eq!(encode_luminance(0.5, MIN_LUMINANCE_UNITS_PER_CDM2), 5_000);
        assert_eq!(
            encode_luminance(6.56, MIN_LUMINANCE_UNITS_PER_CDM2),
            u16::MAX
        );
        assert_eq!(
            encode_luminance(100.0, MIN_LUMINANCE_UNITS_PER_CDM2),
            u16::MAX
        );
        // Rounding is to nearest, so a value under half a unit is not one.
        assert_eq!(encode_luminance(0.00001, MIN_LUMINANCE_UNITS_PER_CDM2), 0);
    }

    #[test]
    fn a_range_that_runs_backwards_is_refused_not_inverted() {
        let backwards = Metadata {
            max_luminance: 100.0,
            min_luminance: 500.0,
            ..own_metadata()
        };
        assert_eq!(backwards.encode(), None, "a maximum below the minimum");
        // The other order is a frame like any other: what is refused is a
        // request that runs backwards, not the numbers in it.
        let swapped = Metadata {
            max_luminance: 500.0,
            min_luminance: 100.0,
            ..own_metadata()
        };
        assert!(swapped.encode().is_some(), "the other order is sendable");

        // The right way round, byte for byte.
        let forwards = Metadata {
            max_luminance: 1_000.0,
            min_luminance: 0.5,
            ..own_metadata()
        };
        let bytes = forwards.encode().expect("a sane range encodes");
        assert_eq!(max_luminance_at(&bytes), 1_000);
        assert_eq!(min_luminance_at(&bytes), 5_000);
        assert_eq!(Metadata::decode(&bytes), Some(forwards));
    }

    #[test]
    fn a_range_that_only_inverts_once_rounded_is_refused() {
        // The two ends are rounded to nearest in different units — the floor in
        // ten-thousandths of a cd/m², the ceiling in whole cd/m² — so a range
        // that runs the right way round in cd/m² can still land inverted in the
        // frame. The check runs on what the fields will carry as well as on the
        // request, because it is the frame a display reads.
        let rounded = Metadata {
            max_luminance: 5.0001,
            min_luminance: 5.00006,
            ..own_metadata()
        };
        assert!(
            luminance_range_is_sane(rounded.min_luminance, rounded.max_luminance),
            "the request is the right way round"
        );
        assert_eq!(rounded.encode(), None);
    }

    #[test]
    fn a_request_that_cannot_name_a_frame_stays_in_sdr() {
        let frame = hdr_metadata_bytes().expect("the frame this file sends reads back");
        // Entering HDR commits the BT.2020 colorspace and the PQ frame.
        assert_eq!(request(true, Some(frame)), ("BT2020_RGB", Some(frame)));
        // Leaving it names the default and clears the metadata slot, whatever
        // frame could have been built.
        assert_eq!(request(false, Some(frame)), ("Default", None));
        assert_eq!(request(false, None), ("Default", None));
        // And a request to enter HDR with no frame to send is the SDR pair: the
        // output stays on the picture it already had instead of being handed a
        // curve nothing defines.
        assert_eq!(request(true, None), ("Default", None));
    }

    /// Two raw `Colorspace` values. Only equality is ever asked of them — the
    /// driver decides what a variant is worth — so any two distinct numbers
    /// stand for "the one asked for" and "another one".
    const WANTED_COLORSPACE: property::RawValue = 11;
    const OTHER_COLORSPACE: property::RawValue = 12;

    #[test]
    fn a_read_back_that_states_the_commit_is_accepted() {
        let frame = hdr_metadata_bytes().expect("the frame this file sends reads back");
        // What a connector that took the commit reads back as: the colorspace
        // that was asked for, and a blob holding the frame that was sent.
        assert_eq!(
            committed_mismatch(
                WANTED_COLORSPACE,
                WANTED_COLORSPACE,
                Some(frame),
                7,
                Some(&frame)
            ),
            None
        );
        // And leaving HDR: the slot cleared, no blob to read.
        assert_eq!(
            committed_mismatch(WANTED_COLORSPACE, WANTED_COLORSPACE, None, 0, None),
            None
        );
    }

    #[test]
    fn a_read_back_that_does_not_state_the_commit_is_refused() {
        let frame = hdr_metadata_bytes().expect("the frame this file sends reads back");

        // A driver that resolved Colorspace to something else. The panel is not
        // in the colour space this compositor is converting for.
        assert!(
            committed_mismatch(
                WANTED_COLORSPACE,
                OTHER_COLORSPACE,
                Some(frame),
                7,
                Some(&frame)
            )
            .is_some(),
            "a colorspace that reads back as another value"
        );

        // A driver that took the commit and dropped the metadata blob: the
        // panel is in SDR while the caller is about to record it as HDR and
        // tell every client so. This is the case the return code cannot see.
        assert!(
            committed_mismatch(WANTED_COLORSPACE, WANTED_COLORSPACE, Some(frame), 0, None)
                .is_some(),
            "an HDR request whose metadata slot reads back empty"
        );

        // A blob that holds another frame — a driver that wrote its own, or one
        // this compositor did not send.
        let mut other = frame;
        other[field(std::mem::offset_of!(HdrMetadataInfoframe, eotf))] = Eotf::Hlg.code();
        assert!(
            committed_mismatch(
                WANTED_COLORSPACE,
                WANTED_COLORSPACE,
                Some(frame),
                7,
                Some(&other)
            )
            .is_some(),
            "a blob that states another frame"
        );

        // And a blob that does not state a frame at all: the wrong size is what
        // the kernel itself refuses, and the reads that never saw it.
        assert!(
            committed_mismatch(
                WANTED_COLORSPACE,
                WANTED_COLORSPACE,
                Some(frame),
                7,
                Some(&frame[1..])
            )
            .is_some(),
            "a blob that is not a frame"
        );

        // A slot holding a blob whose bytes could not be read back: nothing
        // states a frame there, so nothing may be recorded from it.
        assert!(
            committed_mismatch(WANTED_COLORSPACE, WANTED_COLORSPACE, Some(frame), 7, None)
                .is_some(),
            "a blob that could not be read"
        );

        // Leaving HDR but the slot still holding a blob: a screen recorded as
        // SDR that is still being fed a PQ frame.
        assert!(
            committed_mismatch(WANTED_COLORSPACE, WANTED_COLORSPACE, None, 7, Some(&frame))
                .is_some(),
            "an SDR request whose metadata slot kept its blob"
        );
    }

    /// Which assignments a commit writes through to the connector — a kernel
    /// writes all of them, and the variants are the drivers this file has to
    /// survive: one that resolved `Colorspace` somewhere else, one that dropped
    /// the blob, and one that took the request and wrote nothing.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Writes {
        All,
        ColorspaceOnly,
        MetadataOnly,
        None,
    }

    /// One commit as it was handed to the card: the flags, and the property
    /// assignments that went with them.
    type RecordedCommit = (
        AtomicCommitFlags,
        Vec<(property::Handle, property::RawValue)>,
    );

    /// A connector that answers without a kernel.
    ///
    /// `property::Info` and the contents of an enum are built by the drm crate
    /// from an ioctl and by nothing else, so there is no way to hand `find_property`
    /// a fake — the whole connector path was unreachable from a test. This is
    /// the other side of `Card`: the same three answers (`property`, blobs,
    /// `commit`), held in memory, and a commit that writes through to the values
    /// a read-back sees, as a kernel does.
    struct Fixture {
        properties: std::cell::RefCell<Vec<(String, Prop)>>,
        /// The blobs a commit handed to the connector, by id. A destroyed blob
        /// stays readable: the kernel holds its own reference, which is why
        /// destroying it after the commit is safe.
        blobs: std::cell::RefCell<Vec<(u64, Vec<u8>)>>,
        commits: std::cell::RefCell<Vec<RecordedCommit>>,
        created: std::cell::RefCell<Vec<u64>>,
        destroyed: std::cell::RefCell<Vec<u64>>,
        writes: std::cell::Cell<Writes>,
        refuse: std::cell::Cell<bool>,
    }

    /// Handles are device-local numbers; these two only have to be distinct.
    const COLORSPACE_HANDLE: u32 = 1;
    const METADATA_HANDLE: u32 = 2;
    const BT2020: property::RawValue = 11;
    const DEFAULT: property::RawValue = 0;
    /// The first blob a fixture creates, so a test can name the id a commit is
    /// expected to carry without hunting for it.
    const FIRST_BLOB: u64 = 7;

    fn handle(raw: u32) -> property::Handle {
        smithay::reexports::drm::control::from_u32(raw).expect("a non-zero handle")
    }

    impl Fixture {
        /// A connector with both properties, `Colorspace` offering `named` and
        /// sitting on `current`, and an empty metadata slot.
        fn new(named: &[(&str, property::RawValue)], current: property::RawValue) -> Fixture {
            Fixture {
                properties: std::cell::RefCell::new(vec![
                    (
                        "Colorspace".to_owned(),
                        Prop {
                            handle: handle(COLORSPACE_HANDLE),
                            value: current,
                            variants: named
                                .iter()
                                .map(|(name, value)| ((*name).to_owned(), *value))
                                .collect(),
                        },
                    ),
                    (
                        "HDR_OUTPUT_METADATA".to_owned(),
                        Prop {
                            handle: handle(METADATA_HANDLE),
                            value: 0,
                            variants: Vec::new(),
                        },
                    ),
                ]),
                blobs: std::cell::RefCell::new(Vec::new()),
                commits: std::cell::RefCell::new(Vec::new()),
                created: std::cell::RefCell::new(Vec::new()),
                destroyed: std::cell::RefCell::new(Vec::new()),
                writes: std::cell::Cell::new(Writes::All),
                refuse: std::cell::Cell::new(false),
            }
        }

        /// Without this property — the connector a display claims to be when the
        /// kernel does not offer one half of the switch.
        fn remove(&self, name: &str) {
            self.properties.borrow_mut().retain(|(n, _)| n != name);
        }

        /// Put a value into a property the way a kernel or an earlier commit
        /// would have.
        fn set(&self, name: &str, value: property::RawValue) {
            if let Some((_, prop)) = self
                .properties
                .borrow_mut()
                .iter_mut()
                .find(|(n, _)| n == name)
            {
                prop.value = value;
            }
        }

        /// A blob the connector already holds, as a previous commit left it.
        fn hold_blob(&self, id: u64, bytes: &[u8]) {
            self.blobs.borrow_mut().push((id, bytes.to_vec()));
        }

        fn writes(&self, how: Writes) {
            self.writes.set(how);
        }

        fn refuse(&self) {
            self.refuse.set(true);
        }

        fn commits(&self) -> Vec<RecordedCommit> {
            self.commits.borrow().clone()
        }

        fn created(&self) -> Vec<u64> {
            self.created.borrow().clone()
        }

        fn destroyed(&self) -> Vec<u64> {
            self.destroyed.borrow().clone()
        }
    }

    impl Card for Fixture {
        fn property(&self, name: &str) -> Option<Prop> {
            self.properties
                .borrow()
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, prop)| prop.clone())
        }

        fn create_blob(&self, frame: &[u8; FRAME_BYTES]) -> anyhow::Result<u64> {
            let id = FIRST_BLOB + self.created.borrow().len() as u64;
            self.created.borrow_mut().push(id);
            self.hold_blob(id, frame);
            Ok(id)
        }

        fn blob(&self, id: property::RawValue) -> anyhow::Result<Vec<u8>> {
            self.blobs
                .borrow()
                .iter()
                .find(|(blob, _)| *blob == id)
                .map(|(_, bytes)| bytes.clone())
                .ok_or_else(|| anyhow::anyhow!("the connector holds no blob {id}"))
        }

        fn destroy_blob(&self, id: u64) {
            self.destroyed.borrow_mut().push(id);
        }

        fn commit(
            &self,
            flags: AtomicCommitFlags,
            assignments: &[(property::Handle, property::RawValue)],
        ) -> anyhow::Result<()> {
            self.commits
                .borrow_mut()
                .push((flags, assignments.to_vec()));
            if self.refuse.get() {
                anyhow::bail!("the hardware will not take it");
            }
            for (property, value) in assignments {
                let name = if *property == handle(COLORSPACE_HANDLE) {
                    "Colorspace"
                } else {
                    "HDR_OUTPUT_METADATA"
                };
                let lands = match self.writes.get() {
                    Writes::All => true,
                    Writes::ColorspaceOnly => name == "Colorspace",
                    Writes::MetadataOnly => name == "HDR_OUTPUT_METADATA",
                    Writes::None => false,
                };
                if lands {
                    self.set(name, *value);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn capable_needs_both_properties_and_the_bt2020_variant() {
        let both = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        assert!(capable_on(&both));

        // A display with `Colorspace` and no `HDR_OUTPUT_METADATA` would take
        // the primaries and none of the curve, which is worse than SDR.
        let no_metadata = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        no_metadata.remove("HDR_OUTPUT_METADATA");
        assert!(!capable_on(&no_metadata), "no metadata property");

        let no_colorspace = Fixture::new(&[("BT2020_RGB", BT2020)], DEFAULT);
        no_colorspace.remove("Colorspace");
        assert!(!capable_on(&no_colorspace), "no colorspace property");

        // Both properties, but not the variant this switch writes: there is no
        // BT.2020 mode to put the display in.
        let sdr_only = Fixture::new(&[("Default", DEFAULT), ("sRGB", 1)], DEFAULT);
        assert!(!capable_on(&sdr_only), "no BT2020_RGB variant");
    }

    #[test]
    fn properties_names_the_variant_the_request_asks_for() {
        let card = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);

        let (handles, values, frame) =
            properties_on(&card, true).expect("both properties are listed");
        assert_eq!(
            handles,
            vec![handle(COLORSPACE_HANDLE), handle(METADATA_HANDLE)],
            "the commit names both properties"
        );
        assert_eq!(
            values,
            vec![BT2020, 0],
            "the metadata slot is left for the blob"
        );
        assert_eq!(
            frame,
            hdr_metadata_bytes(),
            "entering HDR sends the PQ frame"
        );

        let (_, values, frame) = properties_on(&card, false).expect("both properties are listed");
        assert_eq!(values, vec![DEFAULT, 0], "leaving HDR names Default");
        assert_eq!(frame, None, "and clears the metadata slot");

        // A display that cannot name the variant cannot be switched at all, and
        // a missing property is the same answer.
        let unnamed = Fixture::new(&[("sRGB", 1)], DEFAULT);
        assert_eq!(properties_on(&unnamed, false), None, "no Default variant");
        let missing = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        missing.remove("HDR_OUTPUT_METADATA");
        assert!(
            properties_on(&missing, true).is_none(),
            "a missing property is not switchable"
        );
    }

    #[test]
    fn set_commits_the_colorspace_and_the_blob_and_reads_them_back() {
        let card = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        set_on(&card, true).expect("a card that takes the commit");

        let commits = card.commits();
        assert_eq!(commits.len(), 2, "tested first, then committed");
        assert_eq!(
            commits[0].0,
            AtomicCommitFlags::TEST_ONLY | AtomicCommitFlags::ALLOW_MODESET,
            "the first commit is the test, and it may modeset"
        );
        assert_eq!(
            commits[1].0,
            AtomicCommitFlags::ALLOW_MODESET,
            "the second is the commit itself"
        );

        let blob = card.created()[0];
        let wanted = [
            (handle(COLORSPACE_HANDLE), BT2020),
            (handle(METADATA_HANDLE), blob),
        ];
        assert_eq!(commits[0].1, wanted);
        assert_eq!(
            commits[1].1, wanted,
            "the test and the commit are the same request"
        );
        assert_eq!(
            card.property("HDR_OUTPUT_METADATA")
                .expect("it is listed")
                .value,
            blob,
            "the connector ended up holding the blob"
        );
        assert_eq!(
            card.destroyed(),
            vec![blob],
            "the blob is dropped once the connector holds its own reference"
        );
    }

    #[test]
    fn set_is_refused_when_the_connector_does_not_settle_where_it_committed() {
        // A driver that resolved Colorspace to something else: the panel is not
        // in the colour space this compositor is converting for.
        let elsewhere = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        elsewhere.writes(Writes::MetadataOnly);
        let why = set_on(&elsewhere, true).expect_err("a resolved-elsewhere colorspace");
        assert!(
            format!("{why:#}").contains("did not end up in the state it was committed to"),
            "{why:#}"
        );
        assert_eq!(
            elsewhere.destroyed().len(),
            1,
            "the blob is dropped whether or not the commit was taken"
        );

        // A driver that took the commit and dropped the blob: the panel is in
        // SDR while the caller is about to record it as HDR and tell every
        // client so. This is the case a return code cannot see.
        let dropped = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        dropped.writes(Writes::ColorspaceOnly);
        let why = set_on(&dropped, true).expect_err("a dropped blob");
        assert!(
            format!("{why:#}").contains("metadata slot reads back empty"),
            "{why:#}"
        );
    }

    #[test]
    fn set_reports_a_refused_commit_and_does_not_read_back_a_refused_one() {
        let card = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], DEFAULT);
        card.refuse();
        // Nothing lands, so a read-back would also find a mismatch; the error
        // has to be the refusal, which is only possible if the read-back is
        // gated on the commit reporting success.
        card.writes(Writes::None);
        let why = set_on(&card, true).expect_err("a card that will not take it");
        assert!(
            format!("{why:#}").contains("the display refused HDR"),
            "{why:#}"
        );
        assert_eq!(
            card.commits().len(),
            1,
            "the real commit is not sent after a failed test"
        );
    }

    #[test]
    fn leaving_hdr_names_default_and_clears_the_slot() {
        // A screen this file switched, as the connector holds it: BT.2020 and a
        // blob.
        let card = Fixture::new(&[("BT2020_RGB", BT2020), ("Default", DEFAULT)], BT2020);
        let frame = hdr_metadata_bytes().expect("the frame this file sends reads back");
        card.hold_blob(FIRST_BLOB, &frame);
        card.set("HDR_OUTPUT_METADATA", FIRST_BLOB);
        assert!(enabled_on(&card), "Colorspace names BT2020_RGB");
        assert!(
            states_on(&card, true),
            "the slot holds the frame this file sends, so the connector states HDR"
        );

        set_on(&card, false).expect("leaving HDR");
        assert_eq!(
            card.created(),
            Vec::<u64>::new(),
            "leaving HDR builds no frame"
        );
        let commits = card.commits();
        let wanted = [
            (handle(COLORSPACE_HANDLE), DEFAULT),
            (handle(METADATA_HANDLE), 0),
        ];
        assert_eq!(commits[0].1, wanted, "Default colorspace, slot cleared");
        assert_eq!(commits[1].1, wanted);
        assert!(!enabled_on(&card), "and the connector says so afterwards");
        assert!(
            states_on(&card, false),
            "an SDR request is stated by the slot"
        );
    }

    #[test]
    fn a_connector_that_lists_no_colorspace_is_never_in_hdr() {
        let card = Fixture::new(&[("BT2020_RGB", BT2020)], BT2020);
        card.remove("Colorspace");
        assert!(!enabled_on(&card));
        // And an unknown state is not one to switch out of blindly.
        assert!(!states_on(&card, false));
        assert!(!states_on(&card, true));
    }
}
