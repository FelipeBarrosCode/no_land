#ifndef NOLAND_VIDEO_RENDERER_H
#define NOLAND_VIDEO_RENDERER_H

#include "noland_moonlight.h"
#include "noland_latency_telemetry.h"

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct nl_video_frame_metadata {
  int32_t frame_number;
  int32_t frame_type;
  int32_t full_length;
  uint16_t host_processing_latency;
  uint64_t receive_time_us;
  uint64_t enqueue_time_us;
  uint64_t presentation_time_us;
  uint32_t rtp_timestamp;
  uint8_t hdr_active;
  uint8_t colorspace;
} nl_video_frame_metadata_t;

typedef int (*nl_video_frame_callback)(void* user_data, const void* decode_unit, const nl_video_frame_metadata_t* frame);

typedef struct nl_video_renderer {
  bool configured;
  bool started;
  bool surface_attached;
  int32_t video_format;
  int32_t width;
  int32_t height;
  int32_t redraw_rate;
  nl_surface_descriptor_t surface;
  nl_video_frame_metadata_t last_frame;
  uint64_t submitted_frame_count;
  uint64_t dropped_frame_count;
  nl_latency_config_t latency_config;
  uint32_t client_refresh_rate_x100;
  nl_latency_telemetry_t telemetry;
  void* platform_context;
  nl_video_frame_callback frame_processor;
  void* frame_processor_user_data;
#if defined(__linux__)
  uint32_t decoder_policy;
  /* Notification only: the owner must stop/join from its control thread. */
  void (*decoder_failure_callback)(void* user_data, const char* message);
  void* decoder_failure_user_data;
#endif
} nl_video_renderer_t;

void nl_video_renderer_init(nl_video_renderer_t* renderer);
void nl_video_renderer_destroy(nl_video_renderer_t* renderer);
void nl_video_renderer_set_latency_config(nl_video_renderer_t* renderer, const nl_latency_config_t* config, uint32_t client_refresh_rate_x100);
void nl_video_renderer_attach_surface(nl_video_renderer_t* renderer, const nl_surface_descriptor_t* surface);
void nl_video_renderer_detach_surface(nl_video_renderer_t* renderer);
int nl_video_renderer_setup(nl_video_renderer_t* renderer, int video_format, int width, int height, int redraw_rate);
void nl_video_renderer_start(nl_video_renderer_t* renderer);
void nl_video_renderer_stop(nl_video_renderer_t* renderer);
void nl_video_renderer_cleanup(nl_video_renderer_t* renderer);
void nl_video_renderer_set_frame_processor(nl_video_renderer_t* renderer, nl_video_frame_callback processor, void* user_data);
int nl_video_renderer_submit_frame(nl_video_renderer_t* renderer, const void* decode_unit, const nl_video_frame_metadata_t* frame);
bool nl_video_renderer_is_ready(const nl_video_renderer_t* renderer);
bool nl_video_renderer_is_session_active(const nl_video_renderer_t* renderer);

void nl_video_renderer_platform_attach_surface(nl_video_renderer_t* renderer, const nl_surface_descriptor_t* surface);
void nl_video_renderer_platform_detach_surface(nl_video_renderer_t* renderer);
#if defined(__linux__)
void nl_video_renderer_platform_resize_surface(nl_video_renderer_t* renderer, uint32_t width, uint32_t height);
void nl_video_renderer_platform_set_surface_visible(nl_video_renderer_t* renderer, bool visible);
#endif
int nl_video_renderer_platform_setup(nl_video_renderer_t* renderer, int video_format, int width, int height, int redraw_rate);
void nl_video_renderer_platform_start(nl_video_renderer_t* renderer);
void nl_video_renderer_platform_stop(nl_video_renderer_t* renderer);
void nl_video_renderer_platform_cleanup(nl_video_renderer_t* renderer);
#if defined(__APPLE__)
void nl_video_renderer_platform_read_display_performance(nl_video_renderer_t* renderer, nl_performance_stats_t* output);
#endif
int nl_video_renderer_platform_submit_frame(nl_video_renderer_t* renderer, const void* decode_unit, const nl_video_frame_metadata_t* frame);
void nl_video_renderer_platform_set_overlay_text(nl_video_renderer_t* renderer, const char* text);

void nl_video_renderer_set_overlay_text(nl_video_renderer_t* renderer, const char* text);

#ifdef __cplusplus
}
#endif

#endif
