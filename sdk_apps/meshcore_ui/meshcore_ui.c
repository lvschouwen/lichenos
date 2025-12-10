
#include <stdio.h>

#define SDL_MAIN_USE_CALLBACKS 1 /* use the callbacks instead of main() */
#include <SDL3/SDL.h>
#include <SDL3/SDL_main.h>
#include <badgevms/keyboard.h>
#include <badgevms/device.h>

#define SDL_WINDOW_WIDTH     720
#define SDL_WINDOW_HEIGHT    720

#define SDL_SCANCODE_RED     292
#define SDL_SCANCODE_ORANGE  293
#define SDL_SCANCODE_YELLOW  294
#define SDL_SCANCODE_GREEN   295
#define SDL_SCANCODE_BLUE    296
#define SDL_SCANCODE_PURPLE  297

#define P1 "\033[96m\033[1m[MeshCore UI]\033[0m \033[94m"
#define P2 "\033[0m\n"
static void pp(char text[]) {
    printf("%s%s%s", P1, text, P2);
}

#include <stddef.h>
#include <ctype.h>

#define min(a, b) ((a) < (b) ? (a) : (b))

static void hexdump(const char *s, size_t sz) {
    for (size_t i = 0; i < sz; i += 16) {
        printf(P1 "%04zx| ", i);
        size_t n = min(sz - i, 16);
        size_t j;
        for (j = 0; j < n; j++) {
            printf("%02x ", s[i + j]);
        }
        while (j++ < 16) {
            printf("   ");
        }
        printf("|");
        for (j = 0; j < n; j++) {
            putchar(isprint(s[i + j]) ? s[i + j] : '.');
        }
        printf("|" P2);
    }
}


uart_device_t *uart;

typedef struct {
    SDL_Window   *window;
    SDL_Renderer *renderer;
} AppState;


static SDL_AppResult action1() {
    // CMD_DEVICE_QEURY (22)
    char* data = "<\x02\x00\x16\x03";
    int len = uart->_write(data, 5);
    printf(P1 "Wrote %d bytes" P2, len);

    return SDL_APP_CONTINUE;
}

static SDL_AppResult action2() {
    // CMD_APP_START (1)
    char* data = "<\x0e\x00\x01\x04      WHY2025";
    int len = uart->_write(data, 18);
    printf(P1 "Wrote %d bytes" P2, len);

    return SDL_APP_CONTINUE;
}

static SDL_AppResult action3() {
    // CMD_SEND_SELF_ADVERT (7) flood
    char* data = "<\x02\x00\x07\x01";
    int len = uart->_write(data, 5);
    printf(P1 "Wrote %d bytes" P2, len);

    return SDL_APP_CONTINUE;
}

static SDL_AppResult action4() {
    // CMD_SEND_SELF_ADVERT (7) direct
    char* data = "<\x02\x00\x07\x00";
    int len = uart->_write(data, 5);
    printf(P1 "Wrote %d bytes" P2, len);

    return SDL_APP_CONTINUE;
}

static SDL_AppResult action5() {
    pp("Not implemented (5)");
    return SDL_APP_CONTINUE;
}

static SDL_AppResult action6() {
    pp("Not implemented (6)");

    return SDL_APP_CONTINUE;
}


static SDL_AppResult handle_key_event_(SDL_Scancode key_code) {
    switch (key_code) {
        case SDL_SCANCODE_ESCAPE:    return SDL_APP_SUCCESS;
        case KEY_SCANCODE_SQUARE:    return action1();
        case KEY_SCANCODE_TRIANGLE:  return action2();
        case KEY_SCANCODE_CROSS:     return action3();
        case KEY_SCANCODE_CIRCLE:    return action4();
        case KEY_SCANCODE_CLOUD:     return action5();
        case KEY_SCANCODE_DIAMOND:   return action6();
        default: break;
    }
    return SDL_APP_CONTINUE;
}

SDL_AppResult SDL_AppIterate(void *appstate) {
    AppState     *as  = (AppState *)appstate;

    char data[1024] = {};
    int len = uart->_read(data);

    if(len > 0) {
        printf(P1 "Read %d bytes:" P2, len);
        printf(P1 "  ->  [%s]" P2, data);
        hexdump(data, len);
    }

    SDL_RenderPresent(as->renderer);
    return SDL_APP_CONTINUE;
}

SDL_AppResult SDL_AppInit(void **appstate, int argc, char *argv[]) {
    pp("Starting...");
    if (!SDL_Init(SDL_INIT_VIDEO)) {
        printf(P1 "Couldn't initialize SDL: %s" P2, SDL_GetError());
        return SDL_APP_FAILURE;
    }

    AppState *as = (AppState *)SDL_calloc(1, sizeof(AppState));
    if (!as) {
        return SDL_APP_FAILURE;
    }

    *appstate = as;

    as->window = SDL_CreateWindow("MeshCore UI", SDL_WINDOW_WIDTH, SDL_WINDOW_HEIGHT, SDL_WINDOW_FULLSCREEN);
    if (!as->window) {
        printf(P1 "Failed to create window: %s" P2, SDL_GetError());
        return SDL_APP_FAILURE;
    }

    // Create renderer
    as->renderer = SDL_CreateRenderer(as->window, NULL);
    if (!as->renderer) {
        printf(P1 "Failed to create renderer: %s" P2, SDL_GetError());
        return SDL_APP_FAILURE;
    }

    uart = (uart_device_t *)device_get("UART0");

    return SDL_APP_CONTINUE;
}

SDL_AppResult SDL_AppEvent(void *appstate, SDL_Event *event) {
    switch (event->type) {
        case SDL_EVENT_QUIT: return SDL_APP_SUCCESS;
        case SDL_EVENT_KEY_DOWN: return handle_key_event_(event->key.scancode);
        default: break;
    }
    return SDL_APP_CONTINUE;
}

void SDL_AppQuit(void *appstate, SDL_AppResult result) {
    if (appstate != NULL) {
        AppState *as = (AppState *)appstate;
        SDL_DestroyRenderer(as->renderer);
        SDL_DestroyWindow(as->window);
        SDL_free(as);
    }
}
