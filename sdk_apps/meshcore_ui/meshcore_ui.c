
#include <stdio.h>

#define SDL_MAIN_USE_CALLBACKS 1 /* use the callbacks instead of main() */
#include <SDL3/SDL.h>
#include <SDL3/SDL_main.h>


#define SDL_WINDOW_WIDTH           720
#define SDL_WINDOW_HEIGHT          720


#define P1 "\033[96m\033[1m[MeshCore UI]\033[0m \033[94m"
#define P2 "\033[0m\n"
static void pp(char text[]) {
    printf("%s%s%s", P1, text, P2);
}


typedef struct {
    SDL_Window   *window;
    SDL_Renderer *renderer;
} AppState;

static SDL_AppResult handle_key_event_(SDL_Scancode key_code) {
    switch (key_code) {
        /* Quit. */
        case SDL_SCANCODE_ESCAPE: return SDL_APP_SUCCESS;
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

    // Create window first
    as->window = SDL_CreateWindow("MeshCore UI", SDL_WINDOW_WIDTH, SDL_WINDOW_HEIGHT, SDL_WINDOW_FULLSCREEN);
    if (!as->window) {
        printf(P1 "Failed to create window: %s" P2, SDL_GetError());
        return SDL_APP_FAILURE;
    }

    // Check display capabilities
    SDL_DisplayID          display      = SDL_GetDisplayForWindow(as->window);
    SDL_DisplayMode const *current_mode = SDL_GetCurrentDisplayMode(display);
    if (current_mode) {
        printf(
            P1 "Current display mode: %dx%d @%.2fHz, format: %s" P2,
            current_mode->w,
            current_mode->h,
            current_mode->refresh_rate,
            SDL_GetPixelFormatName(current_mode->format)
        );
    }

    // Create renderer
    as->renderer = SDL_CreateRenderer(as->window, NULL);
    if (!as->renderer) {
        printf(P1 "Failed to create renderer: %s" P2, SDL_GetError());
        return SDL_APP_FAILURE;
    }

    // Check renderer properties
    SDL_PropertiesID props = SDL_GetRendererProperties(as->renderer);
    if (props) {
        char const *name = SDL_GetStringProperty(props, SDL_PROP_RENDERER_NAME_STRING, "Unknown");
        printf(P1 "Renderer: %s" P2, name);

        SDL_PixelFormat const *formats =
            (SDL_PixelFormat const *)SDL_GetPointerProperty(props, SDL_PROP_RENDERER_TEXTURE_FORMATS_POINTER, NULL);
        if (formats) {
            pp("Supported texture formats:");
            for (int j = 0; formats[j] != SDL_PIXELFORMAT_UNKNOWN; j++) {
                printf(P1 "  Format %d: %s" P2, j, SDL_GetPixelFormatName(formats[j]));
            }
        }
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
