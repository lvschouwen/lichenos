
#include <stdio.h>

#define SDL_MAIN_USE_CALLBACKS 1 /* use the callbacks instead of main() */
#include <SDL3/SDL.h>
#include <SDL3/SDL_main.h>
#include <badgevms/keyboard.h>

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


typedef struct {
    SDL_Window   *window;
    SDL_Renderer *renderer;
} AppState;


static SDL_AppResult action1() {
    pp("roooood");
    return SDL_APP_CONTINUE;
}

static SDL_AppResult action2() {
    pp("oranje!");
    return SDL_APP_CONTINUE;
}

static SDL_AppResult action3() {
    pp("geel :\\");
    return SDL_APP_CONTINUE;
}

static SDL_AppResult action4() {
    pp("groeoeoeoeoeoen?");
    return SDL_APP_CONTINUE;
}

static SDL_AppResult action5() {
    pp("hey deze tekst is ook blauw");
    return SDL_APP_CONTINUE;
}

static SDL_AppResult action6() {
    pp("Hey boekenwuurm");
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
