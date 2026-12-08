//! `pcr skill`: a Claude Code skill (`SKILL.md`) that teaches an agent to operate `pcr`.
//! The prose is `skill.md`; the tool table and the command reference are generated, so
//! they follow the code.

use photo_cruiser_core::Tool;

const TEMPLATE: &str = include_str!("skill.md");

/// The skill for `cli`, the `pcr` command.
pub fn markdown(cli: &mut clap::Command) -> String {
    cli.build();
    TEMPLATE
        .replace("{{version}}", env!("CARGO_PKG_VERSION"))
        .replace("{{tools}}", &tools())
        .replace("{{help}}", &help(cli))
}

fn tools() -> String {
    let mut out = String::from(
        "| tool | range | neutral | opens at | what it does |\n| --- | --- | --- | --- | --- |\n",
    );
    for tool in Tool::ALL {
        let (opens, what) = describe(tool);
        let name = serde_json::to_value(tool).expect("tool serialises");
        let range = tool.range();
        out += &format!(
            "| `{}` | {} to {} | {} | {opens} | {}: {what} |\n",
            name.as_str().expect("tool name is a string"),
            range.start(),
            range.end(),
            tool.neutral(),
            tool.label(),
        );
    }
    out.trim_end().to_string()
}

/// The tool's opening value and what it does, for the skill.
fn describe(tool: Tool) -> (&'static str, &'static str) {
    match tool {
        Tool::Straighten => (
            "auto (levels the photo's lines, within ±10°)",
            "turns the photo by degrees, clockwise positive, and cuts off the empty corners (the \
             largest rectangle of the photo's shape inside it, at the photo's resolution). Done \
             before the crop: the crop is a part of the straightened photo, in the same \
             coordinates as before (so it never reaches outside it). The opening angle is \
             measured on the whole photo; 0 if it has no clear level or upright lines.",
        ),
        Tool::Levels => (
            "0.5",
            "per channel, the darkest and brightest 0.5% become black and white (also fixes colour \
             casts). 0–1 blends from the original to that, 1–2 raises the clipping to 5%.",
        ),
        Tool::Warmth => (
            "auto (grey-world white balance)",
            "white balance along the colour temperature: + warmer (amber), − cooler (blue), 1 = 100 \
             mired. Auto makes the average colour neutral, so it also cools a sunset; it doesn't \
             fix green or magenta casts. Applied after levels.",
        ),
        Tool::Dehaze => (
            "0.2",
            "removes haze, like darktable's haze removal. Its distance is fixed at darktable's \
             default 0.2, so far haze is only partly removed whatever the value; higher values \
             mostly clear nearer parts. No effect when over 5% of the photo is clipped white. \
             `haze_removal` is accepted too. Applied after warmth, before exposure.",
        ),
        Tool::Exposure => (
            "auto (average brightness to middle grey)",
            "brightness in EV (stops), linear light × 2^value. Applied after levels.",
        ),
        Tool::ShadowsHighlights => (
            "0.45",
            "lifts dark areas and pulls back bright ones towards middle grey, by area (edge-aware, \
             so detail keeps its contrast), like darktable's tone equalizer \"compress \
             shadows/highlights\": soft 0.25, medium 0.45, strong 0.65. `tones` is accepted too. \
             Applied after exposure.",
        ),
        Tool::LocalContrast => (
            "1.25",
            "brings out detail, darktable's local contrast (local Laplacian filter) at its \"detail\" \
             slider (1 = 100%, no change; 1.33 is darktable's \"clarity\", 2 an HDR look). \
             Detail at every scale gets stronger, fine detail too, so the photo looks sharper; \
             edges get a smooth ramp, no ringing. `clarity` is accepted too. Applied after \
             shadows & highlights.",
        ),
        Tool::Contrast => (
            "1.2",
            "an S-curve like darktable's sigmoid contrast (1 = no change, 2 strong): shadows \
             darker, highlights brighter, middle grey, black and white stay. Per channel, so \
             colours get a little stronger too. Applied after local contrast.",
        ),
        Tool::Colour => (
            "1",
            "colourfulness, darktable's \"basic colorfulness: standard\" × the value, more in the \
             shadows than the highlights. `color` is accepted too.",
        ),
        Tool::Sharpen => (
            "0.5",
            "unsharp mask amount, like darktable's sharpen (radius 2 px of the full-size photo, \
             threshold 0.5, both fixed; 0 = no change). The radius scales with the render, so a \
             `--max-side` render or the app's preview look like the full-size save. Applied after \
             Colour, before Vignette.",
        ),
        Tool::Vignette => (
            "-0.5",
            "darker (−) or brighter (+) corners, like darktable's vignette at its default shape \
             (fall-off from 80% to 130% of half the longer side, a circle). Relative to the \
             cropped frame. Applied last.",
        ),
    }
}

/// Every subcommand's `--help`, one section each.
fn help(cli: &clap::Command) -> String {
    let mut out = String::new();
    for sub in cli.get_subcommands().filter(|s| s.get_name() != "help") {
        let text = sub.clone().render_long_help().to_string();
        // Arguments without a description leave a whitespace line and a blank one.
        let mut lines: Vec<&str> = Vec::new();
        for line in text.trim_end().lines().map(str::trim_end) {
            if !(line.is_empty() && lines.last().is_some_and(|l| l.is_empty())) {
                lines.push(line);
            }
        }
        out += &format!("### `pcr {}`\n\n```text\n{}\n```\n\n", sub.get_name(), lines.join("\n"));
    }
    out.trim_end().to_string() + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use photo_cruiser_core::EditStack;

    #[test]
    fn covers_every_command_and_tool() {
        let mut cli = crate::Cli::command();
        let md = markdown(&mut cli);
        assert!(md.starts_with("---\nname: pcr\ndescription: "), "frontmatter");
        assert!(!md.contains("{{"), "placeholder left");
        for sub in cli.get_subcommands().filter(|s| s.get_name() != "help") {
            assert!(md.contains(&format!("### `pcr {}`", sub.get_name())), "{}", sub.get_name());
        }
        for tool in Tool::ALL {
            let name = serde_json::to_value(tool).unwrap();
            assert!(md.contains(&format!("| `{}` |", name.as_str().unwrap())), "{tool:?}");
        }
    }

    /// The JSON examples are valid: the edit stack parses, the sidecar is a stack too.
    #[test]
    fn examples_parse() {
        let blocks: Vec<&str> =
            TEMPLATE.split("```json\n").skip(1).map(|b| b.split("```").next().unwrap()).collect();
        assert_eq!(blocks.len(), 2);
        for b in blocks {
            let stack = EditStack::from_json(b).unwrap_or_else(|e| panic!("{e}: {b}"));
            assert!(!stack.ops.is_empty());
        }
    }
}
