-- Hyprland config for the lumen test image.
-- Hyprland 0.57 reads Lua config (~/.config/hypr/hyprland.lua), not .conf.

hl.config({
    xwayland = { enabled = false },  -- nested sessions deadlock on host XWayland
    decoration = { rounding = 0, blur = false },
    misc = {
        disable_hyprland_logo = true,
        disable_splash_rendering = true,
        vrr = false,
    },
    input = { kb_layout = "us" },
})