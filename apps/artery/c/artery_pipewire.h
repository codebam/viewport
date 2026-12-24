// SPDX-License-Identifier: GPL-3.0-or-later
// PipeWire video producer, notification audio playback, and optional
// Ogg Vorbis decoder shim for Artery (Blood compositor).
#ifndef ARTERY_PIPEWIRE_H
#define ARTERY_PIPEWIRE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Audio sample formats supported by artery_pw_audio_open().
#define ARTERY_PW_AUDIO_F32LE 0
#define ARTERY_PW_AUDIO_S16LE 1

// Video frame memory kind.
#define ARTERY_PW_VIDEO_SHM    0
#define ARTERY_PW_VIDEO_DMABUF 1

typedef struct ArteryPwVideo ArteryPwVideo;
typedef struct ArteryPwAudio ArteryPwAudio;

// Damage rectangle attached via SPA_META_VideoDamage.
typedef struct ArteryPwDamage {
    int32_t x;
    int32_t y;
    int32_t w;
    int32_t h;
} ArteryPwDamage;

// Initialize PipeWire library (idempotent). Returns 0 on success.
int32_t artery_pw_init(void);

// Probe whether a live PipeWire daemon can be connected to. Returns 1 if reachable, 0 if not.
int32_t artery_pw_probe(void);

// ---------------------------------------------------------------------------
// Video stream producer (for org.freedesktop.impl.portal.ScreenCast)
// ---------------------------------------------------------------------------

// Create and connect a pw_thread_loop video source stream.
// drm_fourcc is e.g. 0x34325241 (ARGB8888) or 0x34325258 (XRGB8888).
// Returns NULL on failure.
ArteryPwVideo *artery_pw_video_create(
    const char *stream_name,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t fps_den,
    uint32_t allow_dmabuf
);

// Return the PipeWire node ID exported to xdg-desktop-portal Start(), or 0 if not ready.
uint32_t artery_pw_video_node_id(ArteryPwVideo *v);

// Update active crop region (attached via SPA_META_VideoCrop on queued frames).
void artery_pw_video_set_crop(ArteryPwVideo *v, int32_t x, int32_t y, int32_t w, int32_t h);

// Queue one SHM ARGB/XRGB frame with optional damage rects.
// Returns 0 on success, 1 if no buffer available, <0 on error.
int32_t artery_pw_video_push_shm(
    ArteryPwVideo *v,
    const uint8_t *pixels,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    const ArteryPwDamage *damage,
    uint32_t damage_count,
    uint64_t pts_ns
);

// Queue one DMA-BUF plane descriptor (fd is duplicated/referenced for the frame).
// Returns 0 on success, 1 if no buffer available, <0 on error.
int32_t artery_pw_video_push_dmabuf(
    ArteryPwVideo *v,
    int32_t dmabuf_fd,
    uint32_t offset,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    const ArteryPwDamage *damage,
    uint32_t damage_count,
    uint64_t pts_ns
);

// Destroy the video stream and stop its thread loop.
void artery_pw_video_destroy(ArteryPwVideo *v);

// ---------------------------------------------------------------------------
// Notification audio playback stream (F32LE / S16LE PCM)
// ---------------------------------------------------------------------------

// Open a PipeWire audio playback stream tagged MEDIA_ROLE="Notification".
// Returns NULL on failure.
ArteryPwAudio *artery_pw_audio_open(
    uint32_t rate,
    uint32_t channels,
    int32_t sample_format
);

// Submit interleaved PCM bytes to the stream and start playback.
// Returns bytes accepted, or <0 on error.
int32_t artery_pw_audio_write(ArteryPwAudio *a, const uint8_t *pcm, size_t len);

// Trigger drain (pw_stream_flush(true)) once all samples have been submitted.
int32_t artery_pw_audio_drain(ArteryPwAudio *a);

// Return 1 once playback has drained or timed out, 0 while still playing.
int32_t artery_pw_audio_is_done(ArteryPwAudio *a);

// Close and destroy the audio stream and its thread loop.
void artery_pw_audio_destroy(ArteryPwAudio *a);

// ---------------------------------------------------------------------------
// Optional Ogg Vorbis (.oga/.ogg) decoder via dlopen("libvorbisfile.so.3")
// ---------------------------------------------------------------------------

// Decode an Ogg Vorbis buffer into interleaved float32 PCM (capped at max_samples).
// On success returns 0 and allocates *out_samples (free via artery_pw_pcm_free).
// Returns -2 if libvorbisfile.so.3 is unavailable, -1 on decode error / cap exceeded.
int32_t artery_pw_decode_vorbis(
    const uint8_t *encoded,
    size_t encoded_len,
    uint32_t max_samples,
    float **out_samples,
    uint32_t *out_sample_count,
    uint32_t *out_rate,
    uint32_t *out_channels
);

// Free PCM buffer returned by artery_pw_decode_vorbis().
void artery_pw_pcm_free(float *samples);

#ifdef __cplusplus
}
#endif

#endif // ARTERY_PIPEWIRE_H
