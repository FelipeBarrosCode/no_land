#include "noland_moonlight.h"

#include <SDL.h>
#if defined(__linux__)
#include <SDL_syswm.h>
#endif

#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#if defined(_WIN32)
#include <windows.h>
#endif

#if !defined(__APPLE__)

#define NL_CAPTURE_NONE 0
#define NL_CAPTURE_RELATIVE 1
#define NL_CAPTURE_ABSOLUTE 2

#define NL_MOD_SHIFT 0x01
#define NL_MOD_CTRL 0x02
#define NL_MOD_ALT 0x04
#define NL_MOD_META 0x08

extern void noland_desktop_input_on_relative_mouse(double delta_x, double delta_y);
extern void noland_desktop_input_on_absolute_mouse(double x,
                                                   double y,
                                                   double content_width,
                                                   double content_height);
extern void noland_desktop_input_on_mouse_button(uint8_t button, bool pressed);
extern void noland_desktop_input_on_keyboard(uint16_t virtual_key,
                                             bool pressed,
                                             uint8_t modifiers);
extern void noland_desktop_input_on_vertical_scroll(double amount,
                                                    bool high_resolution);
extern void noland_desktop_input_on_horizontal_scroll(double amount,
                                                      bool high_resolution);
extern void noland_desktop_input_on_focus_changed(bool focused);
extern void noland_desktop_input_on_capture_changed(bool active, int mode);
extern int noland_desktop_input_request_capture(void);
extern void noland_desktop_input_debug_native_event(int kind);

typedef struct nl_desktop_input_context {
  SDL_Window* window;
  SDL_Thread* thread;
  SDL_mutex* mutex;
  uint32_t window_id;
  bool running;
  bool capture_active;
  int capture_mode;
  bool initialized_video;
  bool suppress_next_left_up;
#if defined(__linux__)
  SDL_threadID owner_thread;
  bool armed;
  int armed_mode;
  bool focused;
  bool reported_focus;
  bool keyboard_event_seen;
  uint16_t gtk_keys_down[256];
  Uint32 diagnostic_gtk_keys;
  Uint32 diagnostic_gtk_rejected;
  Uint32 diagnostic_gtk_unmapped;
  bool restore_text_input;
  Uint32 diagnostic_at;
  Uint32 diagnostic_keys;
  Uint32 diagnostic_motion;
  Uint32 diagnostic_other_window;
  Uint32 diagnostic_boundary_batches;
  Uint32 diagnostic_mouse_focus_losses;
  bool discard_pending;
  int capture_result;
  int retries_left;
  Uint32 retry_at;
#if defined(SDL_VIDEO_DRIVER_X11)
  void* xlib;
  Display* display;
  Window xwindow;
  long previous_event_mask;
  bool event_mask_installed;
  Status (*get_window_attributes)(Display*, Window, XWindowAttributes*);
  int (*select_input)(Display*, Window, long);
  int (*get_input_focus)(Display*, Window*, int*);
  Status (*query_tree)(Display*, Window, Window*, Window*, Window**, unsigned int*);
  int (*free_data)(void*);
  int (*grab_server)(Display*);
  int (*ungrab_server)(Display*);
  int (*flush)(Display*);
#endif
#endif
#if defined(_WIN32)
  HWND native_window;
  WNDPROC previous_window_proc;
  volatile LONG cursor_hidden;
#endif
} nl_desktop_input_context_t;

static nl_desktop_input_context_t g_input;

#if defined(_WIN32)
static LRESULT CALLBACK nl_stream_window_proc(HWND window,
                                              UINT message,
                                              WPARAM w_param,
                                              LPARAM l_param) {
  nl_desktop_input_context_t* context = &g_input;
  if (message == WM_SETCURSOR && LOWORD(l_param) == HTCLIENT &&
      InterlockedCompareExchange(&context->cursor_hidden, 0, 0) != 0) {
    SetCursor(NULL);
    return TRUE;
  }

  // Never forward to our own subclass procedure. If the stream window is
  // restored while the native input bridge is being reinstalled, Windows can
  // otherwise return nl_stream_window_proc as the previous procedure and
  // recursively call this function until the process stack overflows.
  if (context->previous_window_proc != NULL &&
      context->previous_window_proc != nl_stream_window_proc) {
    return CallWindowProcW(context->previous_window_proc,
                           window,
                           message,
                           w_param,
                           l_param);
  }
  return DefWindowProcW(window, message, w_param, l_param);
}

static bool nl_install_windows_cursor_guard(nl_desktop_input_context_t* context,
                                            void* window_handle) {
  LONG_PTR previous;
  if (context == NULL || window_handle == NULL) return false;

  // Reinstalling the subclass on the same HWND must not replace our
  // procedure with itself. This can happen when the stream window is reused
  // during Windows display/focus restoration.
  if (context->native_window == (HWND)window_handle &&
      context->previous_window_proc != NULL) {
    return true;
  }

  context->native_window = (HWND)window_handle;
  SetLastError(0);
  previous = SetWindowLongPtrW(context->native_window,
                               GWLP_WNDPROC,
                               (LONG_PTR)nl_stream_window_proc);
  if (previous == 0 && GetLastError() != 0) {
    context->native_window = NULL;
    return false;
  }
  context->previous_window_proc = (WNDPROC)previous;
  if (context->previous_window_proc == nl_stream_window_proc) {
    context->previous_window_proc = NULL;
  }
  return true;
}

static void nl_uninstall_windows_cursor_guard(nl_desktop_input_context_t* context) {
  if (context == NULL) return;
  InterlockedExchange(&context->cursor_hidden, 0);
  if (context->native_window != NULL && context->previous_window_proc != NULL &&
      IsWindow(context->native_window)) {
    SetWindowLongPtrW(context->native_window,
                      GWLP_WNDPROC,
                      (LONG_PTR)context->previous_window_proc);
  }
  context->previous_window_proc = NULL;
  context->native_window = NULL;
  SetCursor(LoadCursorW(NULL, IDC_ARROW));
}
#endif

static uint8_t nl_modifier_bits(SDL_Keymod modifiers) {
  uint8_t bits = 0;
  if ((modifiers & KMOD_SHIFT) != 0) bits |= NL_MOD_SHIFT;
  if ((modifiers & KMOD_CTRL) != 0) bits |= NL_MOD_CTRL;
  if ((modifiers & KMOD_ALT) != 0) bits |= NL_MOD_ALT;
  if ((modifiers & KMOD_GUI) != 0) bits |= NL_MOD_META;
  return bits;
}

static uint8_t nl_mouse_button(uint8_t button) {
  switch (button) {
    case SDL_BUTTON_LEFT: return 0x01;
    case SDL_BUTTON_MIDDLE: return 0x02;
    case SDL_BUTTON_RIGHT: return 0x03;
    case SDL_BUTTON_X1: return 0x04;
    case SDL_BUTTON_X2: return 0x05;
    default: return 0;
  }
}

static uint16_t nl_virtual_key(SDL_Scancode scan, SDL_Keycode key) {
  if (key >= SDLK_a && key <= SDLK_z) return (uint16_t)('A' + (key - SDLK_a));
  if (key >= SDLK_0 && key <= SDLK_9) return (uint16_t)key;
  if (key >= SDLK_F1 && key <= SDLK_F12) return (uint16_t)(0x70 + (key - SDLK_F1));
  if (key >= SDLK_KP_0 && key <= SDLK_KP_9) return (uint16_t)(0x60 + (key - SDLK_KP_0));

  switch (scan) {
    case SDL_SCANCODE_RETURN:
    case SDL_SCANCODE_KP_ENTER: return 0x0D;
    case SDL_SCANCODE_TAB: return 0x09;
    case SDL_SCANCODE_SPACE: return 0x20;
    case SDL_SCANCODE_BACKSPACE: return 0x08;
    case SDL_SCANCODE_ESCAPE: return 0x1B;
    case SDL_SCANCODE_LGUI: return 0x5B;
    case SDL_SCANCODE_RGUI: return 0x5C;
    case SDL_SCANCODE_LSHIFT:
    case SDL_SCANCODE_RSHIFT: return 0x10;
    case SDL_SCANCODE_LCTRL:
    case SDL_SCANCODE_RCTRL: return 0x11;
    case SDL_SCANCODE_LALT:
    case SDL_SCANCODE_RALT: return 0x12;
    case SDL_SCANCODE_CAPSLOCK: return 0x14;
    case SDL_SCANCODE_INSERT: return 0x2D;
    case SDL_SCANCODE_DELETE: return 0x2E;
    case SDL_SCANCODE_HOME: return 0x24;
    case SDL_SCANCODE_END: return 0x23;
    case SDL_SCANCODE_PAGEUP: return 0x21;
    case SDL_SCANCODE_PAGEDOWN: return 0x22;
    case SDL_SCANCODE_LEFT: return 0x25;
    case SDL_SCANCODE_UP: return 0x26;
    case SDL_SCANCODE_RIGHT: return 0x27;
    case SDL_SCANCODE_DOWN: return 0x28;
    case SDL_SCANCODE_MINUS: return 0xBD;
    case SDL_SCANCODE_EQUALS: return 0xBB;
    case SDL_SCANCODE_LEFTBRACKET: return 0xDB;
    case SDL_SCANCODE_RIGHTBRACKET: return 0xDD;
    case SDL_SCANCODE_BACKSLASH: return 0xDC;
    case SDL_SCANCODE_SEMICOLON: return 0xBA;
    case SDL_SCANCODE_APOSTROPHE: return 0xDE;
    case SDL_SCANCODE_GRAVE: return 0xC0;
    case SDL_SCANCODE_COMMA: return 0xBC;
    case SDL_SCANCODE_PERIOD: return 0xBE;
    case SDL_SCANCODE_SLASH: return 0xBF;
    case SDL_SCANCODE_KP_DECIMAL: return 0x6E;
    case SDL_SCANCODE_KP_MULTIPLY: return 0x6A;
    case SDL_SCANCODE_KP_PLUS: return 0x6B;
    case SDL_SCANCODE_NUMLOCKCLEAR: return 0x90;
    case SDL_SCANCODE_KP_DIVIDE: return 0x6F;
    case SDL_SCANCODE_KP_MINUS: return 0x6D;
    default: return 0;
  }
}

static bool nl_release_shortcut(const SDL_KeyboardEvent* event) {
#if defined(__linux__)
  // Each KMOD group contains both left and right bits; either side is sufficient.
  if (event == NULL || event->type != SDL_KEYDOWN ||
      !(event->keysym.mod & KMOD_CTRL) || !(event->keysym.mod & KMOD_ALT) ||
      !(event->keysym.mod & KMOD_SHIFT)) {
    return false;
  }
#else
  SDL_Keymod required = (SDL_Keymod)(KMOD_CTRL | KMOD_ALT | KMOD_SHIFT);
  if (event == NULL || event->type != SDL_KEYDOWN ||
      (event->keysym.mod & required) != required) {
    return false;
  }
#endif
  return event->keysym.scancode == SDL_SCANCODE_Z ||
         event->keysym.scancode == SDL_SCANCODE_Q;
}

#if defined(__linux__)
extern void noland_desktop_input_log_delivery(Uint32 keys, Uint32 motion,
                                             Uint32 other_window, Uint32 boundary_batches,
                                             Uint32 mouse_focus_losses, bool focused,
                                             bool captured, bool mouse_focused);

static bool nl_linux_actual_focus(nl_desktop_input_context_t* context) {
#if defined(SDL_VIDEO_DRIVER_X11)
  Window focus = None;
  int revert;
  bool focused = false;
  if (context->display == NULL || SDL_GetKeyboardFocus() != context->window) return false;

  // Keep the bounded ancestor walk stable against windows disappearing between
  // XGetInputFocus and XQueryTree (BadWindow would otherwise reach Xlib's handler).
  context->grab_server(context->display);
  if (context->get_input_focus(context->display, &focus, &revert)) {
    for (int depth = 0; depth < 32 && focus != None && focus != PointerRoot; ++depth) {
      Window root, parent, *children = NULL;
      unsigned int count;
      if (focus == context->xwindow) {
        focused = true;
        break;
      }
      Status ok = context->query_tree(context->display, focus, &root, &parent, &children, &count);
      if (children != NULL) context->free_data(children);
      if (!ok || parent == focus || focus == root) break;
      focus = parent;
    }
  }
  context->ungrab_server(context->display);
  context->flush(context->display);
  return focused;
#else
  (void)context;
  return false;
#endif
}

static int nl_linux_capture_error(const char* operation) {
  SDL_LogWarn(SDL_LOG_CATEGORY_INPUT, "Linux input: %s failed: %s", operation, SDL_GetError());
  return -1;
}

static int nl_linux_release(nl_desktop_input_context_t* context) {
  bool was_active = context->capture_active;
  int result = 0;
  memset(context->gtk_keys_down, 0, sizeof(context->gtk_keys_down));
  context->capture_active = false;
  context->capture_mode = NL_CAPTURE_NONE;
  // Close the Rust gate before touching the backend, including callers which
  // optimistically called begin_capture before requesting native capture.
  noland_desktop_input_on_capture_changed(false, NL_CAPTURE_NONE);
  context->reported_focus = false;
  // Native admission only: already queued Rust worker/network input is not
  // invalidated here and needs a separate generation/barrier change.
  if (SDL_SetRelativeMouseMode(SDL_FALSE) != 0) result = nl_linux_capture_error("relative release");
  if (SDL_CaptureMouse(SDL_FALSE) != 0) result = nl_linux_capture_error("mouse release");
  SDL_SetWindowGrab(context->window, SDL_FALSE);
  if (SDL_GetWindowGrab(context->window)) {
    SDL_SetError("window grab remained enabled");
    result = nl_linux_capture_error("window release");
  }
  if (SDL_ShowCursor(SDL_ENABLE) < 0) result = nl_linux_capture_error("cursor restore");
  if (was_active) SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: capture suspended");
  return result;
}

static void nl_linux_boundary(nl_desktop_input_context_t* context) {
  context->discard_pending = true;
  context->suppress_next_left_up = false;
  context->retries_left = 3;
  context->retry_at = SDL_GetTicks();
  context->capture_result = nl_linux_release(context);
}

static int nl_linux_reconcile(nl_desktop_input_context_t* context) {
  bool focused = nl_linux_actual_focus(context);
  if (focused != context->focused) {
    nl_linux_boundary(context);
    context->focused = focused;
    SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: focus %s", focused ? "gained" : "lost");
  }
  if (context->reported_focus != focused) {
    noland_desktop_input_on_focus_changed(focused);
    context->reported_focus = focused;
  }
  if (!focused || !context->armed || context->discard_pending) return 1;
  if (context->capture_active) return 0;
  if (context->retries_left == 0 || !SDL_TICKS_PASSED(SDL_GetTicks(), context->retry_at)) {
    return context->capture_result < 0 ? context->capture_result : 1;
  }
  --context->retries_left;
  context->retry_at = SDL_GetTicks() + 50;

  // A new focus generation always passes through release, forcing a relative
  // off/on transition instead of trusting the old application-side cache.
  if (nl_linux_release(context) != 0) goto failed;
  SDL_SetWindowGrab(context->window, SDL_TRUE);
  if (!SDL_GetWindowGrab(context->window)) {
    SDL_SetError("window grab was not enabled");
    nl_linux_capture_error("window grab");
    goto failed;
  }
  if (SDL_CaptureMouse(SDL_TRUE) != 0) {
    nl_linux_capture_error("mouse capture");
    goto failed;
  }
  if (SDL_SetRelativeMouseMode(context->armed_mode == NL_CAPTURE_RELATIVE ? SDL_TRUE : SDL_FALSE) != 0) {
    nl_linux_capture_error("relative capture");
    goto failed;
  }
  if (SDL_ShowCursor(SDL_DISABLE) < 0) {
    nl_linux_capture_error("cursor hide");
    goto failed;
  }
  if (!nl_linux_actual_focus(context)) {
    nl_linux_boundary(context);
    context->focused = false;
    noland_desktop_input_on_focus_changed(false);
    return 1;
  }
  context->capture_active = true;
  context->capture_mode = context->armed_mode;
  context->capture_result = 0;
  noland_desktop_input_on_capture_changed(true, context->capture_mode);
  context->reported_focus = true;
  SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: capture applied (mode=%d)", context->capture_mode);
  return 0;

failed:
  nl_linux_release(context);
  context->capture_result = -1;
  return -1;
}
#else
static void nl_apply_capture_locked(nl_desktop_input_context_t* context,
                                    bool active,
                                    int mode) {
  int target_mode = active ? mode : NL_CAPTURE_NONE;
  if (context == NULL || context->window == NULL) return;
  if (context->capture_active == active && context->capture_mode == target_mode) return;

  context->capture_active = active;
  context->capture_mode = target_mode;
#if defined(_WIN32)
  InterlockedExchange(&context->cursor_hidden, active ? 1 : 0);
#endif
  SDL_SetWindowGrab(context->window, active ? SDL_TRUE : SDL_FALSE);
  SDL_CaptureMouse(active ? SDL_TRUE : SDL_FALSE);
  SDL_SetRelativeMouseMode(active && mode == NL_CAPTURE_RELATIVE ? SDL_TRUE : SDL_FALSE);
  SDL_ShowCursor(active ? SDL_DISABLE : SDL_ENABLE);
#if defined(_WIN32)
  if (active) {
    SetCursor(NULL);
  } else {
    SetCursor(LoadCursorW(NULL, IDC_ARROW));
  }
#endif
  noland_desktop_input_on_capture_changed(active, target_mode);
}
#endif

static bool nl_event_targets_window(const SDL_Event* event, uint32_t window_id) {
  if (event == NULL) return false;
  switch (event->type) {
    case SDL_WINDOWEVENT: return event->window.windowID == window_id;
    case SDL_KEYDOWN:
    case SDL_KEYUP: return event->key.windowID == window_id;
    case SDL_MOUSEMOTION: return event->motion.windowID == window_id;
    case SDL_MOUSEBUTTONDOWN:
    case SDL_MOUSEBUTTONUP: return event->button.windowID == window_id;
    case SDL_MOUSEWHEEL: return event->wheel.windowID == window_id;
    default: return false;
  }
}

static void nl_handle_event(nl_desktop_input_context_t* context, const SDL_Event* event) {
  bool active;
  int mode;
  if (context == NULL || event == NULL) return;

#if defined(__linux__)
  if (!context->focused) return;
#else
  SDL_LockMutex(context->mutex);
#endif
  active = context->capture_active;
  mode = context->capture_mode;

  switch (event->type) {
    case SDL_WINDOWEVENT:
#if !defined(__linux__)
      if (event->window.event == SDL_WINDOWEVENT_FOCUS_GAINED) {
        noland_desktop_input_on_focus_changed(true);
      } else if (event->window.event == SDL_WINDOWEVENT_FOCUS_LOST) {
        noland_desktop_input_on_focus_changed(false);
        nl_apply_capture_locked(context, false, NL_CAPTURE_NONE);
      }
#endif
      break;
    case SDL_MOUSEMOTION:
      noland_desktop_input_debug_native_event(1);
      if (active && mode == NL_CAPTURE_RELATIVE) {
        noland_desktop_input_on_relative_mouse((double)event->motion.xrel,
                                               (double)event->motion.yrel);
      } else if (active && mode == NL_CAPTURE_ABSOLUTE) {
        int width = 0;
        int height = 0;
        SDL_GetWindowSize(context->window, &width, &height);
        if (width > 0 && height > 0) {
          noland_desktop_input_on_absolute_mouse((double)event->motion.x,
                                                 (double)event->motion.y,
                                                 (double)width,
                                                 (double)height);
        }
      }
      break;
    case SDL_MOUSEBUTTONDOWN: {
      uint8_t button;
      noland_desktop_input_debug_native_event(2);
      button = nl_mouse_button(event->button.button);
      if (!active && event->button.button == SDL_BUTTON_LEFT) {
#if defined(__linux__)
        // Never ask Rust to manufacture focus. Only a fresh focused click may
        // re-arm the mode established by an explicit session capture request.
        if (context->armed_mode != NL_CAPTURE_NONE && nl_linux_actual_focus(context)) {
          context->armed = true;
          context->retries_left = 3;
          context->retry_at = SDL_GetTicks();
          if (nl_linux_reconcile(context) == 0) context->suppress_next_left_up = true;
          SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: capture armed by click");
        }
#else
        int requested_mode = noland_desktop_input_request_capture();
        if (requested_mode != NL_CAPTURE_NONE) {
          context->suppress_next_left_up = true;
          nl_apply_capture_locked(context, true, requested_mode);
        }
#endif
      } else if (active && button != 0) {
        noland_desktop_input_on_mouse_button(button, true);
      }
      break;
    }
    case SDL_MOUSEBUTTONUP: {
      uint8_t button;
      noland_desktop_input_debug_native_event(3);
      button = nl_mouse_button(event->button.button);
      if (event->button.button == SDL_BUTTON_LEFT && context->suppress_next_left_up) {
        context->suppress_next_left_up = false;
      } else if (active && button != 0) {
        noland_desktop_input_on_mouse_button(button, false);
      }
      break;
    }
    case SDL_MOUSEWHEEL:
      if (active) {
        bool high_resolution = event->wheel.preciseX != (float)event->wheel.x ||
                               event->wheel.preciseY != (float)event->wheel.y;
        double x = high_resolution ? event->wheel.preciseX * 120.0 : (double)event->wheel.x;
        double y = high_resolution ? event->wheel.preciseY * 120.0 : (double)event->wheel.y;
        if (event->wheel.direction == SDL_MOUSEWHEEL_FLIPPED) {
          x = -x;
          y = -y;
        }
        if (y != 0.0) noland_desktop_input_on_vertical_scroll(y, high_resolution);
        if (x != 0.0) noland_desktop_input_on_horizontal_scroll(x, high_resolution);
      }
      break;
    case SDL_KEYDOWN:
    case SDL_KEYUP:
#if !defined(__linux__)
      noland_desktop_input_debug_native_event(4);
      if (active && event->key.repeat == 0) {
        if (nl_release_shortcut(&event->key)) {
#if defined(__linux__)
          context->armed = false;
          nl_linux_boundary(context);
#else
          nl_apply_capture_locked(context, false, NL_CAPTURE_NONE);
#endif
        } else {
          uint16_t key = nl_virtual_key(event->key.keysym.scancode,
                                        event->key.keysym.sym);
          if (key != 0) {
#if defined(__linux__)
            if (!context->keyboard_event_seen) {
              context->keyboard_event_seen = true;
              SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: first captured keyboard event forwarded");
            }
#endif
            noland_desktop_input_on_keyboard(
                key,
                event->type == SDL_KEYDOWN,
                nl_modifier_bits((SDL_Keymod)event->key.keysym.mod));
          }
        }
      }
#endif
      // Linux uses GTK's owning window connection, never two keyboard sources.
      break;
    default:
      break;
  }

#if !defined(__linux__)
  SDL_UnlockMutex(context->mutex);
#endif
}

#if defined(__linux__)
static uint8_t nl_gtk_modifier_bit(uint16_t key) {
  switch (key) {
    case 0xA0: case 0xA1: return NL_MOD_SHIFT;
    case 0xA2: case 0xA3: return NL_MOD_CTRL;
    case 0xA4: case 0xA5: return NL_MOD_ALT;
    case 0x5B: case 0x5C: return NL_MOD_META;
    default: return 0;
  }
}

bool nl_desktop_input_gtk_key(uint16_t hardware_code, uint16_t key,
                              bool pressed, uint8_t modifiers) {
  nl_desktop_input_context_t* context = &g_input;
  if (context->window == NULL || SDL_ThreadID() != context->owner_thread) return false;
  ++context->diagnostic_gtk_keys;
  // GTK owns keyboard acquisition, but does not grant capture authority. Never
  // synthesize focus or restore capture from a key arriving during a transition.
  if (!context->armed || !context->capture_active || !context->focused ||
      context->discard_pending || !nl_linux_actual_focus(context)) {
    ++context->diagnostic_gtk_rejected;
    return false;
  }
  if (key == 0 || hardware_code >= 256) {
    ++context->diagnostic_gtk_unmapped;
    return false;
  }
  uint16_t previous = context->gtk_keys_down[hardware_code];
  if (pressed && previous != 0) return true; // Remote OS owns key repeat.
  if (!pressed && previous == 0) return true; // Released across a capture boundary.
  if (!pressed) key = previous;
  context->gtk_keys_down[hardware_code] = pressed ? key : 0;
  uint8_t modifier = nl_gtk_modifier_bit(key);
  if (modifier != 0) {
    modifiers &= (uint8_t)~modifier;
    for (int i = 0; i < 256; ++i) {
      if (nl_gtk_modifier_bit(context->gtk_keys_down[i]) == modifier) modifiers |= modifier;
    }
  }
  if (pressed && (key == 'Q' || key == 'Z') &&
      (modifiers & (NL_MOD_CTRL | NL_MOD_ALT | NL_MOD_SHIFT)) ==
                   (NL_MOD_CTRL | NL_MOD_ALT | NL_MOD_SHIFT)) {
    context->armed = false;
    nl_linux_boundary(context);
    SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: explicitly released through GTK");
    return true;
  }
  noland_desktop_input_debug_native_event(4);
  noland_desktop_input_on_keyboard(key, pressed, modifiers);
  if (!context->keyboard_event_seen) {
    context->keyboard_event_seen = true;
    SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: first captured GTK keyboard event forwarded");
  }
  return true;
}

void nl_desktop_input_notify_focus(bool focused) {
  nl_desktop_input_context_t* context = &g_input;
  if (context->window == NULL || SDL_ThreadID() != context->owner_thread) return;
  // GTK and SDL report the same transition independently. A delayed GTK
  // notification must not tear down capture which the pump already restored.
  // Notifications never manufacture focus or arm capture.
  bool actual = nl_linux_actual_focus(context);
  if (focused != actual || actual == context->focused) return;
  nl_linux_boundary(context);
  context->focused = actual;
  if (!actual) noland_desktop_input_on_focus_changed(false);
}

void nl_desktop_input_pump(void) {
  nl_desktop_input_context_t* context = &g_input;
  SDL_Event events[256];
  bool boundary, focused;
  int count;
  if (context->window == NULL || SDL_ThreadID() != context->owner_thread) return;

  SDL_PumpEvents();
  count = SDL_PeepEvents(events, 256, SDL_GETEVENT, SDL_FIRSTEVENT, SDL_LASTEVENT);
  if (count < 0) {
    nl_linux_capture_error("event pump");
    nl_linux_boundary(context);
    return;
  }
  focused = nl_linux_actual_focus(context);
  boundary = context->discard_pending || focused != context->focused || count == 256;
  if (context->capture_active &&
      (!SDL_GetWindowGrab(context->window) ||
       (SDL_GetRelativeMouseMode() == SDL_TRUE) != (context->capture_mode == NL_CAPTURE_RELATIVE))) {
    boundary = true;
  }
  // XI2 raw motion uses SDL's mouse focus, independently of keyboard focus.
  // A late LeaveNotify can clear it while relative mode remains enabled.
  // Re-enter through release/reconcile; never admit windowID=0 as stream input.
  if (context->capture_active && focused &&
      context->capture_mode == NL_CAPTURE_RELATIVE &&
      SDL_GetMouseFocus() != context->window) {
    ++context->diagnostic_mouse_focus_losses;
    boundary = true;
  }
  for (int i = 0; i < count; ++i) {
    bool key = events[i].type == SDL_KEYDOWN || events[i].type == SDL_KEYUP;
    bool motion = events[i].type == SDL_MOUSEMOTION;
    if (key) ++context->diagnostic_keys;
    if (motion) ++context->diagnostic_motion;
    if (!nl_event_targets_window(&events[i], context->window_id)) {
      if (key || motion) ++context->diagnostic_other_window;
      continue;
    }
    // Actual-focus comparison handles gains. A queued gain for a transition
    // already handled by GTK must not reset the newly restored capture again.
    // Keep losses as boundaries, including a leave/return inside one batch.
    if (events[i].type == SDL_WINDOWEVENT &&
        events[i].window.event == SDL_WINDOWEVENT_FOCUS_LOST) boundary = true;
  }
  if (boundary) {
    ++context->diagnostic_boundary_batches;
    nl_linux_boundary(context);
    if (focused != context->focused) {
      SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: focus %s", focused ? "gained" : "lost");
    }
    context->focused = focused;
    // Saturated batches are discarded until we catch up, never replayed into
    // a new capture epoch. No waiting for an event on the UI/video thread.
    context->discard_pending = count == 256;
  } else if (focused) {
    for (int i = 0; i < count && !context->discard_pending; ++i) {
      if (nl_event_targets_window(&events[i], context->window_id)) nl_handle_event(context, &events[i]);
    }
  }
  nl_linux_reconcile(context);
  Uint32 now = SDL_GetTicks();
  if (SDL_TICKS_PASSED(now, context->diagnostic_at)) {
    noland_desktop_input_log_delivery(context->diagnostic_keys,
        context->diagnostic_motion, context->diagnostic_other_window,
        context->diagnostic_boundary_batches, context->diagnostic_mouse_focus_losses,
        context->focused, context->capture_active,
        SDL_GetMouseFocus() == context->window);
    SDL_LogInfo(SDL_LOG_CATEGORY_INPUT,
                "Linux input: 5s GTK keyboard ingress=%u rejected=%u unmapped=%u",
                context->diagnostic_gtk_keys, context->diagnostic_gtk_rejected,
                context->diagnostic_gtk_unmapped);
    context->diagnostic_gtk_keys = context->diagnostic_gtk_rejected = 0;
    context->diagnostic_gtk_unmapped = 0;
    context->diagnostic_keys = context->diagnostic_motion = 0;
    context->diagnostic_other_window = context->diagnostic_boundary_batches = 0;
    context->diagnostic_mouse_focus_losses = 0;
    context->diagnostic_at = now + 5000;
  }
}
#else
static int SDLCALL nl_input_thread(void* data) {
  nl_desktop_input_context_t* context = (nl_desktop_input_context_t*)data;
  while (context != NULL) {
    SDL_Event event;
    bool running;

    SDL_LockMutex(context->mutex);
    running = context->running;
    SDL_UnlockMutex(context->mutex);
    if (!running) break;

    if (SDL_WaitEventTimeout(&event, 8) == SDL_TRUE &&
        nl_event_targets_window(&event, context->window_id)) {
      nl_handle_event(context, &event);
    }
  }
  return 0;
}
#endif

int nl_desktop_input_install(const nl_surface_descriptor_t* surface) {
  nl_desktop_input_context_t* context = &g_input;
  if (surface == NULL || surface->window_handle == NULL) return -1;
  // SDL2 cannot wrap a foreign Wayland surface. Passing its pointer to the
  // X11 backend treats it as an XID and can terminate the app with BadWindow.
  if (surface->surface_type != NL_SURFACE_WINDOWS_HWND &&
      surface->surface_type != NL_SURFACE_X11_WINDOW) {
    return -2;
  }
  if (context->window != NULL) return 0;

  memset(context, 0, sizeof(*context));
#if defined(__linux__)
  context->owner_thread = SDL_ThreadID();
  SDL_LogSetPriority(SDL_LOG_CATEGORY_INPUT, SDL_LOG_PRIORITY_INFO);
#endif
  context->mutex = SDL_CreateMutex();
  if (context->mutex == NULL) return -3;

  SDL_SetHint(SDL_HINT_MOUSE_RELATIVE_MODE_WARP, "0");
  SDL_SetHint(SDL_HINT_MOUSE_RELATIVE_SCALING, "0");
  SDL_SetHint(SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS, "1");
  if ((SDL_WasInit(SDL_INIT_VIDEO) & SDL_INIT_VIDEO) == 0) {
    if (SDL_InitSubSystem(SDL_INIT_VIDEO) != 0) {
      SDL_DestroyMutex(context->mutex);
      memset(context, 0, sizeof(*context));
      return -4;
    }
    context->initialized_video = true;
  }

  context->window = SDL_CreateWindowFrom(surface->window_handle);
  if (context->window == NULL) {
    if (context->initialized_video) SDL_QuitSubSystem(SDL_INIT_VIDEO);
    SDL_DestroyMutex(context->mutex);
    memset(context, 0, sizeof(*context));
    return -5;
  }

#if defined(_WIN32)
  if (!nl_install_windows_cursor_guard(context, surface->window_handle)) {
    SDL_DestroyWindow(context->window);
    if (context->initialized_video) SDL_QuitSubSystem(SDL_INIT_VIDEO);
    SDL_DestroyMutex(context->mutex);
    memset(context, 0, sizeof(*context));
    return -6;
  }
#endif

  context->window_id = SDL_GetWindowID(context->window);
  context->running = true;
#if defined(__linux__)
#if defined(SDL_VIDEO_DRIVER_X11)
  SDL_SysWMinfo info;
  SDL_VERSION(&info.version);
  // SDL loads X11 dynamically too; do not add a new link dependency to the
  // static native library or use the GTK connection from the surface descriptor.
  context->xlib = SDL_LoadObject("libX11.so.6");
  if (context->xlib == NULL || !SDL_GetWindowWMInfo(context->window, &info) ||
      info.subsystem != SDL_SYSWM_X11) goto linux_install_failed;
  context->display = info.info.x11.display;
  context->xwindow = info.info.x11.window;
#define NL_LOAD_X11(field, name) \
  do { \
    void* symbol = SDL_LoadFunction(context->xlib, name); \
    _Static_assert(sizeof(context->field) == sizeof(symbol), "Xlib function pointer size"); \
    memcpy(&context->field, &symbol, sizeof(symbol)); \
    if (context->field == NULL) goto linux_install_failed; \
  } while (0)
  NL_LOAD_X11(get_window_attributes, "XGetWindowAttributes");
  NL_LOAD_X11(select_input, "XSelectInput");
  NL_LOAD_X11(get_input_focus, "XGetInputFocus");
  NL_LOAD_X11(query_tree, "XQueryTree");
  NL_LOAD_X11(free_data, "XFree");
  NL_LOAD_X11(grab_server, "XGrabServer");
  NL_LOAD_X11(ungrab_server, "XUngrabServer");
  NL_LOAD_X11(flush, "XFlush");
#undef NL_LOAD_X11
  {
    XWindowAttributes attributes;
    long required = KeyPressMask | KeyReleaseMask | FocusChangeMask | KeymapStateMask |
                    PointerMotionMask | ButtonReleaseMask | EnterWindowMask |
                    LeaveWindowMask | StructureNotifyMask;
    bool subscribed = false;
    bool click_subscription = false;
    // Foreign windows skip SDL's normal event selection. Use only this X11
    // connection's mask; structure events also keep absolute-mouse geometry fresh.
    // ButtonPress is exclusive, unlike the other masks. Check and select in one
    // server transaction rather than racing GTK and risking an X11 BadAccess.
    context->grab_server(context->display);
    if (context->get_window_attributes(context->display, context->xwindow, &attributes)) {
      context->previous_event_mask = attributes.your_event_mask;
      click_subscription = !(attributes.all_event_masks & ButtonPressMask) ||
                           (attributes.your_event_mask & ButtonPressMask);
      if (click_subscription) required |= ButtonPressMask;
      context->select_input(context->display, context->xwindow,
                            context->previous_event_mask | required);
      context->event_mask_installed = true;
      subscribed = context->get_window_attributes(context->display, context->xwindow, &attributes) &&
                   (attributes.your_event_mask & required) == required;
    }
    context->ungrab_server(context->display);
    context->flush(context->display);
    if (!subscribed) {
      SDL_SetError("wrapped X11 window input subscriptions were not applied");
      goto linux_install_failed;
    }
    if (!click_subscription) {
      // Active SDL pointer grabs still deliver buttons. Do not disable the
      // keyboard/automatic focus recovery just because another client owns clicks.
      SDL_LogWarn(SDL_LOG_CATEGORY_INPUT,
                  "Linux input: uncaptured click subscription belongs to another X11 client; use explicit capture to re-arm");
    }
    SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: X11 keyboard, pointer and focus events subscribed");
  }
  // This bridge forwards physical keys, not SDL text commits. SDL starts text
  // input by default, letting the local IME consume keys (and synchronously wait
  // on D-Bus) before forwarding. Text composition belongs to the remote desktop.
  context->restore_text_input = SDL_IsTextInputActive() == SDL_TRUE;
  SDL_StopTextInput();
  context->diagnostic_at = SDL_GetTicks() + 5000;
  context->discard_pending = true;
  noland_desktop_input_on_capture_changed(false, NL_CAPTURE_NONE);
  SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: installed on UI/video owner; physical-key mode");
  return 0;

linux_install_failed:
  nl_linux_capture_error("X11 focus initialization");
#else
  SDL_LogWarn(SDL_LOG_CATEGORY_INPUT, "Linux input: SDL X11 support is required");
#endif
  nl_desktop_input_uninstall();
  return -7;
#else
  context->thread = SDL_CreateThread(nl_input_thread, "noland-input", context);
  if (context->thread == NULL) {
#if defined(_WIN32)
    nl_uninstall_windows_cursor_guard(context);
#endif
    SDL_DestroyWindow(context->window);
    if (context->initialized_video) SDL_QuitSubSystem(SDL_INIT_VIDEO);
    SDL_DestroyMutex(context->mutex);
    memset(context, 0, sizeof(*context));
    return -6;
  }

  return 0;
#endif
}

void nl_desktop_input_uninstall(void) {
  nl_desktop_input_context_t* context = &g_input;
  if (context->mutex == NULL) return;

#if defined(__linux__)
  if (SDL_ThreadID() != context->owner_thread) return;
  context->armed = false;
  nl_linux_release(context);
  noland_desktop_input_on_focus_changed(false);
#if defined(SDL_VIDEO_DRIVER_X11)
  if (context->event_mask_installed) {
    context->select_input(context->display, context->xwindow, context->previous_event_mask);
    context->flush(context->display);
    context->event_mask_installed = false;
  }
  if (context->xlib != NULL) SDL_UnloadObject(context->xlib);
#endif
  SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: uninstalled");
#else
  SDL_LockMutex(context->mutex);
  nl_apply_capture_locked(context, false, NL_CAPTURE_NONE);
  context->running = false;
  SDL_UnlockMutex(context->mutex);
  {
    SDL_Event wake_event;
    SDL_zero(wake_event);
    wake_event.type = SDL_USEREVENT;
    SDL_PushEvent(&wake_event);
  }

  if (context->thread != NULL) {
    SDL_WaitThread(context->thread, NULL);
    context->thread = NULL;
  }
#endif
#if defined(_WIN32)
  nl_uninstall_windows_cursor_guard(context);
#endif
  if (context->window != NULL) {
    SDL_DestroyWindow(context->window);
    context->window = NULL;
  }
#if defined(__linux__)
  if (context->restore_text_input && !context->initialized_video) SDL_StartTextInput();
#endif
  if (context->initialized_video) SDL_QuitSubSystem(SDL_INIT_VIDEO);
  SDL_DestroyMutex(context->mutex);
  memset(context, 0, sizeof(*context));
}

int nl_desktop_input_set_capture_active(bool active, int mode) {
  nl_desktop_input_context_t* context = &g_input;
  if (context->mutex == NULL || context->window == NULL) return 1;
  if (active && mode != NL_CAPTURE_RELATIVE && mode != NL_CAPTURE_ABSOLUTE) return -1;

#if defined(__linux__)
  if (SDL_ThreadID() != context->owner_thread) return -1;
  context->armed = active;
  if (active) context->armed_mode = mode;
  nl_linux_boundary(context);
  SDL_LogInfo(SDL_LOG_CATEGORY_INPUT, "Linux input: capture %s", active ? "armed" : "disarmed");
  if (!active) return context->capture_result;
  nl_desktop_input_pump();
  return context->capture_active ? 0 : (context->capture_result < 0 ? context->capture_result : 1);
#else
  SDL_LockMutex(context->mutex);
  nl_apply_capture_locked(context, active, mode);
  SDL_UnlockMutex(context->mutex);
  return 0;
#endif
}

#else

int nl_desktop_input_install(const nl_surface_descriptor_t* surface) {
  (void)surface;
  return -1;
}

void nl_desktop_input_uninstall(void) {}

int nl_desktop_input_set_capture_active(bool active, int mode) {
  (void)active;
  (void)mode;
  return -1;
}

#endif
