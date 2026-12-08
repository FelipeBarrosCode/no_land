#ifndef NOLAND_X11_INPUT_H
#define NOLAND_X11_INPUT_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

struct x11_input;

/* Initialize Xlib threading before any Xlib call in the process. Then call
 * these operations serially. Open uses the dedicated local DISPLAY (:N or
 * :N.0) and XAUTHORITY supplied by the supervisor. No fallback. */
bool x11_input_init_threads(void);
struct x11_input *x11_input_open(void);
void x11_input_close(struct x11_input *input);
void x11_input_release_all(struct x11_input *input);

/* Sunshine's Moonlight Windows VK and GameStream mouse button IDs. */
bool x11_input_key(struct x11_input *input, uint16_t vk, bool release);
bool x11_input_button(struct x11_input *input, int button, bool release);
bool x11_input_relative(struct x11_input *input, int dx, int dy);
bool x11_input_absolute(struct x11_input *input, float root_x, float root_y);
bool x11_input_scroll(struct x11_input *input, int distance, bool horizontal);
bool x11_input_location(struct x11_input *input, int *x, int *y);

#ifdef __cplusplus
}
#endif
#endif
