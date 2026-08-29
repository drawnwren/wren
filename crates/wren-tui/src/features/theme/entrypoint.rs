use anyhow::{Result, anyhow, bail};

use crate::App;
use crate::parse_catppuccin_flavor;
use crate::features::{BoundCommand, BoundEx, ex};
use wren_host::Entrypoint;
use wren_view::{EditorTheme, RgbColor};

pub const ENTRYPOINT: Entrypoint = Entrypoint { name: "theme", commands: &[], ex_commands: &[], keymap_groups: &[] };

pub const COMMANDS: &[BoundCommand] = &[];

pub const EX_COMMANDS: &[BoundEx] = &[ex(&["colorscheme", "Catppuccin"], App::set_colorscheme), ex(&["setcolor"], App::set_theme_color)];

impl App {
    pub(crate) fn set_colorscheme(&mut self, mut words: std::str::SplitWhitespace<'_>) -> Result<()> {
        let requested = words.next().unwrap_or("catppuccin");
        let flavor = parse_catppuccin_flavor(requested).ok_or_else(|| anyhow!("unknown Catppuccin flavor {requested:?}"))?;
        self.theme = EditorTheme::for_flavor(flavor);
        self.set_message(format!("colorscheme catppuccin-{}", flavor.identifier()))
    }

    pub(crate) fn set_theme_color(&mut self, mut words: std::str::SplitWhitespace<'_>) -> Result<()> {
        let name = words.next().ok_or_else(|| anyhow!("usage: setcolor SLOT #RRGGBB"))?;
        let value = words.next().ok_or_else(|| anyhow!("usage: setcolor SLOT #RRGGBB"))?;
        let color = RgbColor::from_hex(value).ok_or_else(|| anyhow!("invalid RGB color {value:?}; expected #RRGGBB"))?;
        if !self.theme.set(name, color) {
            bail!("unknown Catppuccin color slot {name:?}");
        }
        self.set_message(format!("theme {name}=#{:02x}{:02x}{:02x}", color.red, color.green, color.blue))
    }
}
