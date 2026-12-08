#pragma once

#include <stdint.h>

/* State sent by Sunshine to its local, per-controller helper. */
struct noland_gamepad_state {
    uint32_t buttons;
    int16_t left_x, left_y, right_x, right_y;
    uint8_t left_trigger, right_trigger;
};
