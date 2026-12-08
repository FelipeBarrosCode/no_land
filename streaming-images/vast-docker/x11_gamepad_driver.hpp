#pragma once

#include "x11_gamepad.h"

#include <array>
#include <cerrno>
#include <chrono>
#include <csignal>
#include <cstdlib>
#include <mutex>
#include <poll.h>
#include <spawn.h>
#include <string_view>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <thread>
#include <unistd.h>

class noland_gamepads {
    static constexpr char helper[] = "/opt/noland/sunshine-x11/libexec/noland-x11-gamepad";
    static constexpr char runtime[] = "/opt/noland/runtime/session/run";
    static constexpr char directory[] = "/opt/noland/runtime/session/run/gamepads";
    struct pad {
        int socket = -1;
        pid_t worker = -1;

        void stop() {
            if (socket >= 0) {
                close(socket);
                socket = -1;
            }
            if (worker <= 0)
                return;
            int status;
            for (int attempt = 0; attempt < 100; ++attempt) {
                pid_t result = waitpid(worker, &status, WNOHANG);
                if (result == worker || (result < 0 && errno == ECHILD)) {
                    worker = -1;
                    return;
                }
                std::this_thread::sleep_for(std::chrono::milliseconds(10));
            }
            kill(worker, SIGKILL);
            while (waitpid(worker, &status, 0) < 0 && errno == EINTR) {}
            worker = -1;
        }
    };

    std::array<pad, platf::MAX_GAMEPADS> pads;
    std::mutex mutex;

    static bool private_directory(const char *path) {
        struct stat info {};
        return lstat(path, &info) == 0 && S_ISDIR(info.st_mode) &&
               info.st_uid == geteuid() && (info.st_mode & 0077) == 0;
    }

public:
    const bool enabled;

    noland_gamepads(): enabled([] {
        const char *xdg = std::getenv("XDG_RUNTIME_DIR");
        return geteuid() != 0 && xdg && std::string_view(xdg) == runtime &&
               private_directory(runtime) && access(helper, X_OK) == 0 &&
               (mkdir(directory, 0700) == 0 || errno == EEXIST) &&
               private_directory(directory);
    }()) {}

    ~noland_gamepads() {
        clear();
    }

    int allocate(int id) {
        std::lock_guard lock(mutex);
        if (!enabled || id < 0 || id >= static_cast<int>(pads.size()) || pads[id].socket >= 0)
            return -1;
        int channel[2];
        if (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, channel) < 0)
            return -1;
        auto &target = pads[id];
        posix_spawn_file_actions_t actions;
        int result = posix_spawn_file_actions_init(&actions);
        if (result == 0) {
            result = posix_spawn_file_actions_adddup2(&actions, channel[1], STDIN_FILENO);
            if (result == 0) {
                char command[] = "noland-x11-gamepad";
                char sockets[] = "SELKIES_JS_SOCKET_PATH=/opt/noland/runtime/session/run/gamepads";
                char preload[] = "LD_PRELOAD=/opt/noland/sunshine-x11/lib/noland-gamepad/selkies_input_interposer.so";
                char *args[] = {command, nullptr};
                char *env[] = {sockets, preload, nullptr};
                result = posix_spawn(&target.worker, helper, &actions, nullptr, args, env);
            }
            posix_spawn_file_actions_destroy(&actions);
        }
        close(channel[1]);
        if (result != 0) {
            close(channel[0]);
            target.worker = -1;
            return -1;
        }
        target.socket = channel[0];
        pollfd ready {target.socket, POLLIN, 0};
        char reply;
        if (poll(&ready, 1, 1500) != 1 ||
            recv(target.socket, &reply, 1, MSG_DONTWAIT) != 1 || reply != 1) {
            target.stop();
            return -1;
        }
        return 0;
    }

    void update(int id, const platf::gamepad_state_t &state) {
        std::lock_guard lock(mutex);
        if (id < 0 || id >= static_cast<int>(pads.size()) || pads[id].socket < 0)
            return;
        const noland_gamepad_state frame {
            state.buttonFlags, state.lsX, state.lsY, state.rsX, state.rsY, state.lt, state.rt,
        };
        auto &target = pads[id];
        if (send(target.socket, &frame, sizeof(frame), MSG_DONTWAIT | MSG_NOSIGNAL) !=
            static_cast<ssize_t>(sizeof(frame)))
            target.stop();
    }

    void release(int id) {
        std::lock_guard lock(mutex);
        if (id >= 0 && id < static_cast<int>(pads.size()))
            pads[id].stop();
    }

    void clear() {
        std::lock_guard lock(mutex);
        for (auto &pad: pads)
            pad.stop();
    }
};
