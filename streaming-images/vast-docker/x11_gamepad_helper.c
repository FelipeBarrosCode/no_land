/* This process alone preloads Selkies' userspace uinput implementation. */
#define _GNU_SOURCE
#include "x11_gamepad.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/uinput.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static const struct {
    uint32_t mask;
    uint16_t code;
} buttons[] = {
    {0x0010, BTN_START}, {0x0020, BTN_SELECT}, {0x0040, BTN_THUMBL},
    {0x0080, BTN_THUMBR}, {0x0100, BTN_TL}, {0x0200, BTN_TR},
    {0x0400, BTN_MODE}, {0x1000, BTN_SOUTH}, {0x2000, BTN_EAST},
    {0x4000, BTN_WEST}, {0x8000, BTN_NORTH},
};

static const struct {
    uint16_t code;
    int minimum, maximum;
} axes[] = {
    {ABS_X, -32768, 32767}, {ABS_Y, -32768, 32767},
    {ABS_RX, -32768, 32767}, {ABS_RY, -32768, 32767},
    {ABS_Z, 0, 255}, {ABS_RZ, 0, 255}, {ABS_HAT0X, -1, 1}, {ABS_HAT0Y, -1, 1},
};

static int setup_gamepad(int fd) {
    if (ioctl(fd, UI_SET_EVBIT, EV_KEY) || ioctl(fd, UI_SET_EVBIT, EV_ABS))
        return -1;
    for (size_t i = 0; i < sizeof(buttons) / sizeof(buttons[0]); ++i) {
        if (ioctl(fd, UI_SET_KEYBIT, buttons[i].code))
            return -1;
    }
    for (size_t i = 0; i < sizeof(axes) / sizeof(axes[0]); ++i) {
        struct uinput_abs_setup axis = {
            .code = axes[i].code,
            .absinfo = {.minimum = axes[i].minimum, .maximum = axes[i].maximum},
        };
        if (ioctl(fd, UI_SET_ABSBIT, axis.code) || ioctl(fd, UI_ABS_SETUP, &axis))
            return -1;
    }
    struct uinput_setup device = {
        .id = {BUS_USB, 0x045e, 0x028e, 0x0114},
        .name = "Xbox 360 Controller (No Land)",
    };
    if (ioctl(fd, UI_DEV_SETUP, &device))
        return -1;
    return ioctl(fd, UI_DEV_CREATE, 0);
}

static int evdev_y(int16_t value) {
    return value == INT16_MIN ? INT16_MAX : -value;
}

static int publish(int fd, const struct noland_gamepad_state *state) {
    const int values[] = {
        state->left_x, evdev_y(state->left_y), state->right_x, evdev_y(state->right_y),
        state->left_trigger, state->right_trigger,
        !!(state->buttons & 0x0008) - !!(state->buttons & 0x0004),
        !!(state->buttons & 0x0002) - !!(state->buttons & 0x0001),
    };
    struct input_event events[sizeof(buttons) / sizeof(buttons[0]) +
                              sizeof(axes) / sizeof(axes[0]) + 1];
    size_t count = 0;
    for (size_t i = 0; i < sizeof(buttons) / sizeof(buttons[0]); ++i) {
        events[count++] = (struct input_event) {
            .type = EV_KEY, .code = buttons[i].code, .value = !!(state->buttons & buttons[i].mask),
        };
    }
    for (size_t i = 0; i < sizeof(axes) / sizeof(axes[0]); ++i) {
        events[count++] = (struct input_event) {
            .type = EV_ABS, .code = axes[i].code, .value = values[i],
        };
    }
    events[count++] = (struct input_event) {.type = EV_SYN, .code = SYN_REPORT};
    return write(fd, events, count * sizeof(events[0])) == (ssize_t)(count * sizeof(events[0])) ? 0 : -1;
}

int main(void) {
    struct stat node;
    /* Refuse to create host input devices, even if the provider added one. */
    if (lstat("/dev/uinput", &node) == 0 || errno != ENOENT)
        return 1;
    int fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0)
        return 1;
    struct sockaddr_storage address;
    socklen_t length = sizeof(address);
    if (getsockname(fd, (struct sockaddr *)&address, &length) < 0 || address.ss_family != AF_UNIX ||
        setup_gamepad(fd) < 0) {
        perror("No Land virtual gamepad");
        close(fd);
        return 1;
    }

    struct noland_gamepad_state state = {0};
    if (send(STDIN_FILENO, "\1", 1, MSG_NOSIGNAL) == 1) {
        ssize_t size;
        while ((size = recv(STDIN_FILENO, &state, sizeof(state), MSG_TRUNC)) != 0) {
            if (size < 0 && errno == EINTR)
                continue;
            if (size != (ssize_t)sizeof(state) || publish(fd, &state) < 0)
                break;
        }
    }
    state = (struct noland_gamepad_state) {0};
    publish(fd, &state);
    ioctl(fd, UI_DEV_DESTROY, 0);
    close(fd);
    return 0;
}
