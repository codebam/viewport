// SPDX-License-Identifier: GPL-3.0-or-later
// PipeWire video producer, notification audio playback, and optional
// libvorbisfile Ogg Vorbis decoder shim for Artery (Blood compositor).
#define _GNU_SOURCE
#include "artery_pipewire.h"

#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>

#define ARTERY_PW_MAX_DAMAGE 16u
#define ARTERY_PW_RING_BYTES (4u * 1024u * 1024u)

static pthread_once_t g_pw_once = PTHREAD_ONCE_INIT;

static void pw_init_once(void) {
    pw_init(NULL, NULL);
}

int32_t artery_pw_init(void) {
    pthread_once(&g_pw_once, pw_init_once);
    return 0;
}

int32_t artery_pw_probe(void) {
    artery_pw_init();
    struct pw_main_loop *loop = pw_main_loop_new(NULL);
    if (!loop) return 0;
    struct pw_context *ctx = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
    if (!ctx) {
        pw_main_loop_destroy(loop);
        return 0;
    }
    struct pw_core *core = pw_context_connect(ctx, NULL, 0);
    int ok = (core != NULL);
    if (core) pw_core_disconnect(core);
    pw_context_destroy(ctx);
    pw_main_loop_destroy(loop);
    return ok;
}

// ---------------------------------------------------------------------------
// Video stream producer
// ---------------------------------------------------------------------------

struct ArteryPwVideo {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;

    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    uint32_t allow_dmabuf;
    uint32_t node_id;
    int streaming;

    int32_t crop_x;
    int32_t crop_y;
    int32_t crop_w;
    int32_t crop_h;
};

static void on_video_state_changed(
    void *userdata,
    enum pw_stream_state old_state,
    enum pw_stream_state state,
    const char *error
) {
    (void)old_state;
    (void)error;
    ArteryPwVideo *v = (ArteryPwVideo *)userdata;
    if (state == PW_STREAM_STATE_STREAMING) {
        v->streaming = 1;
        v->node_id = pw_stream_get_node_id(v->stream);
    } else if (state == PW_STREAM_STATE_PAUSED) {
        v->streaming = 0;
        uint32_t id = pw_stream_get_node_id(v->stream);
        if (id != SPA_ID_INVALID) v->node_id = id;
    } else if (state == PW_STREAM_STATE_UNCONNECTED || state == PW_STREAM_STATE_ERROR) {
        v->streaming = 0;
    }
}

static void on_video_param_changed(
    void *userdata,
    uint32_t id,
    const struct spa_pod *param
) {
    ArteryPwVideo *v = (ArteryPwVideo *)userdata;
    if (!param || id != SPA_PARAM_Format) return;

    struct spa_video_info info;
    memset(&info, 0, sizeof(info));
    if (spa_format_parse(param, &info.media_type, &info.media_subtype) < 0) return;
    if (info.media_type != SPA_MEDIA_TYPE_video || info.media_subtype != SPA_MEDIA_SUBTYPE_raw) {
        return;
    }
    if (spa_format_video_raw_parse(param, &info.info.raw) < 0) return;

    v->width = info.info.raw.size.width;
    v->height = info.info.raw.size.height;

    uint32_t stride = v->width * 4u;
    uint32_t buf_size = stride * v->height;
    uint32_t data_types = (1u << SPA_DATA_MemFd) | (1u << SPA_DATA_MemPtr);
    if (v->allow_dmabuf) {
        data_types |= (1u << SPA_DATA_DmaBuf);
    }

    uint8_t buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[4];

    params[0] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 16),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
        SPA_PARAM_BUFFERS_size, SPA_POD_Int((int32_t)buf_size),
        SPA_PARAM_BUFFERS_stride, SPA_POD_Int((int32_t)stride),
        SPA_PARAM_BUFFERS_align, SPA_POD_Int(16),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_Int((int32_t)data_types)
    );
    params[1] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int((int32_t)sizeof(struct spa_meta_header))
    );
    params[2] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoCrop),
        SPA_PARAM_META_size, SPA_POD_Int((int32_t)sizeof(struct spa_meta_region))
    );
    params[3] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoDamage),
        SPA_PARAM_META_size,
        SPA_POD_Int((int32_t)(sizeof(struct spa_meta_region) * ARTERY_PW_MAX_DAMAGE))
    );
    pw_stream_update_params(v->stream, params, 4);
}

static const struct pw_stream_events g_video_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_video_state_changed,
    .param_changed = on_video_param_changed,
};

ArteryPwVideo *artery_pw_video_create(
    const char *stream_name,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t fps_den,
    uint32_t allow_dmabuf
) {
    if (width == 0 || height == 0) return NULL;
    artery_pw_init();

    ArteryPwVideo *v = (ArteryPwVideo *)calloc(1, sizeof(ArteryPwVideo));
    if (!v) return NULL;
    v->width = width;
    v->height = height;
    v->fps_num = fps_num ? fps_num : 60u;
    v->fps_den = fps_den ? fps_den : 1u;
    v->allow_dmabuf = allow_dmabuf;
    v->crop_w = (int32_t)width;
    v->crop_h = (int32_t)height;

    v->loop = pw_thread_loop_new("artery-pw-video", NULL);
    if (!v->loop) {
        free(v);
        return NULL;
    }
    pw_thread_loop_lock(v->loop);
    v->ctx = pw_context_new(pw_thread_loop_get_loop(v->loop), NULL, 0);
    if (!v->ctx) {
        pw_thread_loop_unlock(v->loop);
        pw_thread_loop_destroy(v->loop);
        free(v);
        return NULL;
    }
    v->core = pw_context_connect(v->ctx, NULL, 0);
    if (!v->core) {
        pw_context_destroy(v->ctx);
        pw_thread_loop_unlock(v->loop);
        pw_thread_loop_destroy(v->loop);
        free(v);
        return NULL;
    }

    const char *name = (stream_name && stream_name[0]) ? stream_name : "viewport-screencast";
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_APP_NAME, "viewport",
        PW_KEY_NODE_NAME, name,
        NULL
    );
    v->stream = pw_stream_new(v->core, name, props);
    if (!v->stream) {
        pw_core_disconnect(v->core);
        pw_context_destroy(v->ctx);
        pw_thread_loop_unlock(v->loop);
        pw_thread_loop_destroy(v->loop);
        free(v);
        return NULL;
    }
    pw_stream_add_listener(v->stream, &v->listener, &g_video_events, v);

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[1];
    struct spa_rectangle def_size = SPA_RECTANGLE(width, height);
    struct spa_fraction zero_fps = SPA_FRACTION(0, 1);
    struct spa_fraction max_fps = SPA_FRACTION(v->fps_num, v->fps_den);
    struct spa_fraction min_fps = SPA_FRACTION(1, 1);
    params[0] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(
            3, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA
        ),
        SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&def_size),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&zero_fps),
        SPA_FORMAT_VIDEO_maxFramerate, SPA_POD_CHOICE_RANGE_Fraction(&max_fps, &min_fps, &max_fps)
    );

    enum pw_stream_flags flags = (enum pw_stream_flags)(
        PW_STREAM_FLAG_DRIVER | PW_STREAM_FLAG_MAP_BUFFERS
    );
    if (pw_stream_connect(v->stream, PW_DIRECTION_OUTPUT, PW_ID_ANY, flags, params, 1) < 0) {
        pw_stream_destroy(v->stream);
        pw_core_disconnect(v->core);
        pw_context_destroy(v->ctx);
        pw_thread_loop_unlock(v->loop);
        pw_thread_loop_destroy(v->loop);
        free(v);
        return NULL;
    }
    pw_thread_loop_unlock(v->loop);
    if (pw_thread_loop_start(v->loop) < 0) {
        artery_pw_video_destroy(v);
        return NULL;
    }
    return v;
}

uint32_t artery_pw_video_node_id(ArteryPwVideo *v) {
    if (!v || !v->loop) return 0;
    pw_thread_loop_lock(v->loop);
    uint32_t id = v->node_id;
    if (id == 0 && v->stream) {
        uint32_t sid = pw_stream_get_node_id(v->stream);
        if (sid != SPA_ID_INVALID) {
            id = sid;
            v->node_id = sid;
        }
    }
    pw_thread_loop_unlock(v->loop);
    return id;
}

void artery_pw_video_set_crop(ArteryPwVideo *v, int32_t x, int32_t y, int32_t w, int32_t h) {
    if (!v || !v->loop) return;
    pw_thread_loop_lock(v->loop);
    v->crop_x = x;
    v->crop_y = y;
    v->crop_w = w;
    v->crop_h = h;
    pw_thread_loop_unlock(v->loop);
}

static void attach_video_meta(
    ArteryPwVideo *v,
    struct spa_buffer *sbuf,
    const ArteryPwDamage *damage,
    uint32_t damage_count,
    uint64_t pts_ns
) {
    struct spa_meta_header *hdr = (struct spa_meta_header *)spa_buffer_find_meta_data(
        sbuf, SPA_META_Header, sizeof(*hdr)
    );
    if (hdr) {
        hdr->pts = (int64_t)pts_ns;
        hdr->flags = 0;
    }
    struct spa_meta_region *crop = (struct spa_meta_region *)spa_buffer_find_meta_data(
        sbuf, SPA_META_VideoCrop, sizeof(*crop)
    );
    if (crop) {
        crop->region.position.x = v->crop_x;
        crop->region.position.y = v->crop_y;
        crop->region.size.width = v->crop_w > 0 ? (uint32_t)v->crop_w : v->width;
        crop->region.size.height = v->crop_h > 0 ? (uint32_t)v->crop_h : v->height;
    }
    struct spa_meta *dmg_meta = spa_buffer_find_meta(sbuf, SPA_META_VideoDamage);
    if (dmg_meta && damage && damage_count > 0) {
        uint32_t cap = dmg_meta->size / (uint32_t)sizeof(struct spa_meta_region);
        uint32_t n = damage_count < cap ? damage_count : cap;
        struct spa_meta_region *dst = (struct spa_meta_region *)dmg_meta->data;
        for (uint32_t i = 0; i < n; i++) {
            dst[i].region.position.x = damage[i].x;
            dst[i].region.position.y = damage[i].y;
            dst[i].region.size.width = damage[i].w > 0 ? (uint32_t)damage[i].w : 0u;
            dst[i].region.size.height = damage[i].h > 0 ? (uint32_t)damage[i].h : 0u;
        }
    }
}

int32_t artery_pw_video_push_shm(
    ArteryPwVideo *v,
    const uint8_t *pixels,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    const ArteryPwDamage *damage,
    uint32_t damage_count,
    uint64_t pts_ns
) {
    if (!v || !v->loop || !v->stream || !pixels) return -1;
    pw_thread_loop_lock(v->loop);
    if (!v->streaming) {
        pw_thread_loop_unlock(v->loop);
        return 1;
    }
    struct pw_buffer *pbuf = pw_stream_dequeue_buffer(v->stream);
    if (!pbuf) {
        pw_thread_loop_unlock(v->loop);
        return 1;
    }
    struct spa_buffer *sbuf = pbuf->buffer;
    if (sbuf->n_datas == 0 || !sbuf->datas[0].data) {
        pw_stream_queue_buffer(v->stream, pbuf);
        pw_thread_loop_unlock(v->loop);
        return -1;
    }
    struct spa_data *d = &sbuf->datas[0];
    uint32_t copy_w = (width > 0 && width <= v->width) ? width : v->width;
    uint32_t dst_stride = copy_w * 4u;
    size_t max_bytes = d->maxsize;
    uint32_t copy_h = (height > 0 && height <= v->height) ? height : v->height;
    if (dst_stride > 0 && (size_t)dst_stride * (size_t)copy_h > max_bytes) {
        copy_h = (uint32_t)(max_bytes / dst_stride);
    }
    if (dst_stride > 0 && copy_h > 0) {
        if (stride == dst_stride) {
            memcpy(d->data, pixels, (size_t)dst_stride * (size_t)copy_h);
        } else if (stride >= dst_stride) {
            uint8_t *dst = (uint8_t *)d->data;
            for (uint32_t y = 0; y < copy_h; y++) {
                memcpy(dst + (size_t)y * dst_stride, pixels + (size_t)y * stride, dst_stride);
            }
        }
    }
    d->chunk->offset = 0;
    d->chunk->stride = (int32_t)dst_stride;
    d->chunk->size = dst_stride * copy_h;

    attach_video_meta(v, sbuf, damage, damage_count, pts_ns);
    pw_stream_queue_buffer(v->stream, pbuf);
    pw_thread_loop_unlock(v->loop);
    return 0;
}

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
) {
    if (!v || !v->loop || !v->stream || dmabuf_fd < 0) return -1;
    pw_thread_loop_lock(v->loop);
    struct pw_buffer *pbuf = pw_stream_dequeue_buffer(v->stream);
    if (!pbuf) {
        pw_thread_loop_unlock(v->loop);
        return 1;
    }
    struct spa_buffer *sbuf = pbuf->buffer;
    if (sbuf->n_datas == 0) {
        pw_stream_queue_buffer(v->stream, pbuf);
        pw_thread_loop_unlock(v->loop);
        return -1;
    }
    struct spa_data *d = &sbuf->datas[0];
    d->type = SPA_DATA_DmaBuf;
    d->fd = (int64_t)dmabuf_fd;
    d->mapoffset = 0;
    d->maxsize = stride * height;
    d->chunk->offset = offset;
    d->chunk->stride = (int32_t)stride;
    d->chunk->size = stride * height;
    (void)width;

    attach_video_meta(v, sbuf, damage, damage_count, pts_ns);
    pw_stream_queue_buffer(v->stream, pbuf);
    pw_thread_loop_unlock(v->loop);
    return 0;
}

void artery_pw_video_destroy(ArteryPwVideo *v) {
    if (!v) return;
    if (v->loop) {
        pw_thread_loop_stop(v->loop);
        pw_thread_loop_lock(v->loop);
    }
    if (v->stream) {
        pw_stream_destroy(v->stream);
        v->stream = NULL;
    }
    if (v->core) {
        pw_core_disconnect(v->core);
        v->core = NULL;
    }
    if (v->ctx) {
        pw_context_destroy(v->ctx);
        v->ctx = NULL;
    }
    if (v->loop) {
        pw_thread_loop_unlock(v->loop);
        pw_thread_loop_destroy(v->loop);
        v->loop = NULL;
    }
    free(v);
}

// ---------------------------------------------------------------------------
// Notification audio playback stream
// ---------------------------------------------------------------------------

struct ArteryPwAudio {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;

    uint32_t rate;
    uint32_t channels;
    uint32_t stride;
    int32_t sample_format;

    uint8_t *ring;
    size_t ring_cap;
    size_t rpos;
    size_t wpos;
    size_t avail;
    int drain_requested;
    int flushing;
    int done;
};

static void on_audio_process(void *userdata) {
    ArteryPwAudio *a = (ArteryPwAudio *)userdata;
    struct pw_buffer *pbuf = pw_stream_dequeue_buffer(a->stream);
    if (!pbuf) return;
    struct spa_buffer *sbuf = pbuf->buffer;
    if (sbuf->n_datas == 0 || !sbuf->datas[0].data) {
        pw_stream_queue_buffer(a->stream, pbuf);
        return;
    }
    struct spa_data *d = &sbuf->datas[0];
    uint8_t *dst = (uint8_t *)d->data;
    size_t max_bytes = d->maxsize;
    if (a->stride == 0) {
        pw_stream_queue_buffer(a->stream, pbuf);
        return;
    }
    size_t frames = max_bytes / a->stride;
    size_t take = frames * a->stride;
    if (take > a->avail) {
        take = (a->avail / a->stride) * a->stride;
    }
    size_t copied = 0;
    while (copied < take) {
        size_t chunk = a->ring_cap - a->rpos;
        if (chunk > take - copied) chunk = take - copied;
        memcpy(dst + copied, a->ring + a->rpos, chunk);
        a->rpos = (a->rpos + chunk) % a->ring_cap;
        copied += chunk;
    }
    a->avail -= copied;
    d->chunk->offset = 0;
    d->chunk->stride = (int32_t)a->stride;
    d->chunk->size = (uint32_t)copied;
    pw_stream_queue_buffer(a->stream, pbuf);

    if (a->drain_requested && a->avail == 0 && !a->flushing) {
        a->flushing = 1;
        pw_stream_flush(a->stream, true);
    }
}

static void on_audio_drained(void *userdata) {
    ArteryPwAudio *a = (ArteryPwAudio *)userdata;
    a->done = 1;
}

static const struct pw_stream_events g_audio_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_audio_process,
    .drained = on_audio_drained,
};

ArteryPwAudio *artery_pw_audio_open(
    uint32_t rate,
    uint32_t channels,
    int32_t sample_format
) {
    if (rate == 0 || channels == 0 || channels > 16) return NULL;
    artery_pw_init();

    ArteryPwAudio *a = (ArteryPwAudio *)calloc(1, sizeof(ArteryPwAudio));
    if (!a) return NULL;
    a->rate = rate;
    a->channels = channels;
    a->sample_format = sample_format;
    uint32_t sample_bytes = (sample_format == ARTERY_PW_AUDIO_S16LE) ? 2u : 4u;
    a->stride = channels * sample_bytes;
    a->ring_cap = ARTERY_PW_RING_BYTES;
    a->ring = (uint8_t *)malloc(a->ring_cap);
    if (!a->ring) {
        free(a);
        return NULL;
    }

    a->loop = pw_thread_loop_new("artery-pw-audio", NULL);
    if (!a->loop) {
        free(a->ring);
        free(a);
        return NULL;
    }
    pw_thread_loop_lock(a->loop);
    a->ctx = pw_context_new(pw_thread_loop_get_loop(a->loop), NULL, 0);
    if (!a->ctx) {
        pw_thread_loop_unlock(a->loop);
        pw_thread_loop_destroy(a->loop);
        free(a->ring);
        free(a);
        return NULL;
    }
    a->core = pw_context_connect(a->ctx, NULL, 0);
    if (!a->core) {
        pw_context_destroy(a->ctx);
        pw_thread_loop_unlock(a->loop);
        pw_thread_loop_destroy(a->loop);
        free(a->ring);
        free(a);
        return NULL;
    }
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Notification",
        PW_KEY_APP_NAME, "viewport",
        PW_KEY_NODE_NAME, "viewport-notification",
        NULL
    );
    a->stream = pw_stream_new(a->core, "viewport-notification", props);
    if (!a->stream) {
        pw_core_disconnect(a->core);
        pw_context_destroy(a->ctx);
        pw_thread_loop_unlock(a->loop);
        pw_thread_loop_destroy(a->loop);
        free(a->ring);
        free(a);
        return NULL;
    }
    pw_stream_add_listener(a->stream, &a->listener, &g_audio_events, a);

    uint8_t pod_buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_audio_info_raw info;
    memset(&info, 0, sizeof(info));
    info.format = (sample_format == ARTERY_PW_AUDIO_S16LE)
        ? SPA_AUDIO_FORMAT_S16_LE
        : SPA_AUDIO_FORMAT_F32_LE;
    info.rate = rate;
    info.channels = channels;
    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);

    enum pw_stream_flags flags = (enum pw_stream_flags)(
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS
    );
    if (pw_stream_connect(a->stream, PW_DIRECTION_OUTPUT, PW_ID_ANY, flags, params, 1) < 0) {
        pw_stream_destroy(a->stream);
        pw_core_disconnect(a->core);
        pw_context_destroy(a->ctx);
        pw_thread_loop_unlock(a->loop);
        pw_thread_loop_destroy(a->loop);
        free(a->ring);
        free(a);
        return NULL;
    }
    pw_thread_loop_unlock(a->loop);
    if (pw_thread_loop_start(a->loop) < 0) {
        artery_pw_audio_destroy(a);
        return NULL;
    }
    return a;
}

int32_t artery_pw_audio_write(ArteryPwAudio *a, const uint8_t *pcm, size_t len) {
    if (!a || !a->loop || !pcm) return -1;
    pw_thread_loop_lock(a->loop);
    size_t free_space = a->ring_cap - a->avail;
    size_t take = len < free_space ? len : free_space;
    size_t written = 0;
    while (written < take) {
        size_t chunk = a->ring_cap - a->wpos;
        if (chunk > take - written) chunk = take - written;
        memcpy(a->ring + a->wpos, pcm + written, chunk);
        a->wpos = (a->wpos + chunk) % a->ring_cap;
        written += chunk;
    }
    a->avail += written;
    pw_thread_loop_unlock(a->loop);
    return (int32_t)written;
}

int32_t artery_pw_audio_drain(ArteryPwAudio *a) {
    if (!a || !a->loop) return -1;
    pw_thread_loop_lock(a->loop);
    a->drain_requested = 1;
    if (a->avail == 0 && !a->flushing && a->stream) {
        a->flushing = 1;
        pw_stream_flush(a->stream, true);
    }
    pw_thread_loop_unlock(a->loop);
    return 0;
}

int32_t artery_pw_audio_is_done(ArteryPwAudio *a) {
    if (!a || !a->loop) return 1;
    pw_thread_loop_lock(a->loop);
    int done = a->done;
    pw_thread_loop_unlock(a->loop);
    return done;
}

void artery_pw_audio_destroy(ArteryPwAudio *a) {
    if (!a) return;
    if (a->loop) {
        pw_thread_loop_stop(a->loop);
        pw_thread_loop_lock(a->loop);
    }
    if (a->stream) {
        pw_stream_destroy(a->stream);
        a->stream = NULL;
    }
    if (a->core) {
        pw_core_disconnect(a->core);
        a->core = NULL;
    }
    if (a->ctx) {
        pw_context_destroy(a->ctx);
        a->ctx = NULL;
    }
    if (a->loop) {
        pw_thread_loop_unlock(a->loop);
        pw_thread_loop_destroy(a->loop);
        a->loop = NULL;
    }
    free(a->ring);
    free(a);
}

// ---------------------------------------------------------------------------
// Optional Ogg Vorbis decoder via dlopen("libvorbisfile.so.3")
// ---------------------------------------------------------------------------

typedef struct OvCallbacks {
    size_t (*read_func)(void *ptr, size_t size, size_t nmemb, void *datasource);
    int (*seek_func)(void *datasource, int64_t offset, int whence);
    int (*close_func)(void *datasource);
    long (*tell_func)(void *datasource);
} OvCallbacks;

typedef struct OvInfo {
    int version;
    int channels;
    long rate;
    long bitrate_upper;
    long bitrate_nominal;
    long bitrate_lower;
    long bitrate_window;
    void *codec_setup;
} OvInfo;

typedef struct MemStream {
    const uint8_t *data;
    size_t len;
    size_t pos;
} MemStream;

static size_t mem_read(void *ptr, size_t size, size_t nmemb, void *ds) {
    MemStream *ms = (MemStream *)ds;
    if (size == 0 || nmemb == 0) return 0;
    size_t total = size * nmemb;
    size_t rem = ms->len - ms->pos;
    if (total > rem) total = (rem / size) * size;
    if (total > 0) {
        memcpy(ptr, ms->data + ms->pos, total);
        ms->pos += total;
    }
    return total / size;
}

static int mem_seek(void *ds, int64_t offset, int whence) {
    MemStream *ms = (MemStream *)ds;
    int64_t target = 0;
    if (whence == SEEK_SET) target = offset;
    else if (whence == SEEK_CUR) target = (int64_t)ms->pos + offset;
    else if (whence == SEEK_END) target = (int64_t)ms->len + offset;
    else return -1;
    if (target < 0 || (uint64_t)target > (uint64_t)ms->len) return -1;
    ms->pos = (size_t)target;
    return 0;
}

static int mem_close(void *ds) {
    (void)ds;
    return 0;
}

static long mem_tell(void *ds) {
    MemStream *ms = (MemStream *)ds;
    return (long)ms->pos;
}

typedef struct LibVorbisFile {
    void *handle;
    int loaded;
    int failed;
    int (*ov_open_callbacks)(void *ds, void *vf, const char *init, long ibytes, OvCallbacks cb);
    OvInfo *(*ov_info)(void *vf, int link);
    long (*ov_read_float)(void *vf, float ***pcm_channels, int samples, int *bitstream);
    int (*ov_clear)(void *vf);
} LibVorbisFile;

static pthread_mutex_t g_vf_lock = PTHREAD_MUTEX_INITIALIZER;
static LibVorbisFile g_vf;

static int ensure_vorbisfile(void) {
    pthread_mutex_lock(&g_vf_lock);
    if (g_vf.loaded) {
        pthread_mutex_unlock(&g_vf_lock);
        return 1;
    }
    if (g_vf.failed) {
        pthread_mutex_unlock(&g_vf_lock);
        return 0;
    }
    g_vf.handle = dlopen("libvorbisfile.so.3", RTLD_LAZY | RTLD_LOCAL);
    if (!g_vf.handle) {
        g_vf.handle = dlopen("libvorbisfile.so", RTLD_LAZY | RTLD_LOCAL);
    }
    if (!g_vf.handle) {
        g_vf.failed = 1;
        pthread_mutex_unlock(&g_vf_lock);
        return 0;
    }
    void *p_open = dlsym(g_vf.handle, "ov_open_callbacks");
    void *p_info = dlsym(g_vf.handle, "ov_info");
    void *p_read = dlsym(g_vf.handle, "ov_read_float");
    void *p_clear = dlsym(g_vf.handle, "ov_clear");
    if (!p_open || !p_info || !p_read || !p_clear) {
        g_vf.failed = 1;
        pthread_mutex_unlock(&g_vf_lock);
        return 0;
    }
    memcpy(&g_vf.ov_open_callbacks, &p_open, sizeof(p_open));
    memcpy(&g_vf.ov_info, &p_info, sizeof(p_info));
    memcpy(&g_vf.ov_read_float, &p_read, sizeof(p_read));
    memcpy(&g_vf.ov_clear, &p_clear, sizeof(p_clear));
    g_vf.loaded = 1;
    pthread_mutex_unlock(&g_vf_lock);
    return 1;
}

int32_t artery_pw_decode_vorbis(
    const uint8_t *encoded,
    size_t encoded_len,
    uint32_t max_samples,
    float **out_samples,
    uint32_t *out_sample_count,
    uint32_t *out_rate,
    uint32_t *out_channels
) {
    if (!encoded || !out_samples || !out_sample_count || !out_rate || !out_channels) {
        return -1;
    }
    if (!ensure_vorbisfile()) return -2;

    // OggVorbis_File is ~840 bytes on x86_64; allocate generous opaque storage.
    uint8_t vf_storage[2048];
    memset(vf_storage, 0, sizeof(vf_storage));
    MemStream ms = { encoded, encoded_len, 0 };
    OvCallbacks cb = { mem_read, mem_seek, mem_close, mem_tell };
    if (g_vf.ov_open_callbacks(&ms, vf_storage, NULL, 0, cb) != 0) {
        return -1;
    }
    OvInfo *info = g_vf.ov_info(vf_storage, -1);
    if (!info || info->channels <= 0 || info->rate <= 0) {
        g_vf.ov_clear(vf_storage);
        return -1;
    }
    uint32_t ch = (uint32_t)info->channels;
    uint32_t rate = (uint32_t)info->rate;

    size_t cap = 16384;
    size_t len = 0;
    float *pcm = (float *)malloc(cap * sizeof(float));
    if (!pcm) {
        g_vf.ov_clear(vf_storage);
        return -1;
    }
    int bitstream = 0;
    for (;;) {
        float **ch_bufs = NULL;
        long frames = g_vf.ov_read_float(vf_storage, &ch_bufs, 4096, &bitstream);
        if (frames == 0) break;
        if (frames < 0) {
            free(pcm);
            g_vf.ov_clear(vf_storage);
            return -1;
        }
        size_t add = (size_t)frames * (size_t)ch;
        if (len + add > (size_t)max_samples) {
            free(pcm);
            g_vf.ov_clear(vf_storage);
            return -1;
        }
        if (len + add > cap) {
            size_t new_cap = cap * 2;
            while (new_cap < len + add) new_cap *= 2;
            float *grown = (float *)realloc(pcm, new_cap * sizeof(float));
            if (!grown) {
                free(pcm);
                g_vf.ov_clear(vf_storage);
                return -1;
            }
            pcm = grown;
            cap = new_cap;
        }
        for (long f = 0; f < frames; f++) {
            for (uint32_t c = 0; c < ch; c++) {
                pcm[len++] = ch_bufs[c][f];
            }
        }
    }
    g_vf.ov_clear(vf_storage);
    if (len == 0) {
        free(pcm);
        return -1;
    }
    *out_samples = pcm;
    *out_sample_count = (uint32_t)len;
    *out_rate = rate;
    *out_channels = ch;
    return 0;
}

void artery_pw_pcm_free(float *samples) {
    free(samples);
}
