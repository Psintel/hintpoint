//! Floating regions: rectangles handed to hintpoint from stdin or the configuration, instead of
//! being derived from the screen (spec §3, §5).
//!
//! A region is written `WxH+X+Y`, like `800x600+100+50`, in global logical coordinates. With an
//! output name in front, `@eDP-1:800x600+100+50`, the position is output-local: it is placed on
//! that output, wherever the layout currently puts it, so a helper can report window geometry in
//! the coordinates it knows.

use crate::layout::OutputLayout;
use crate::region::Rect;

/// One region as it was written, before it is placed on the current layout.
#[derive(Debug, Clone, PartialEq)]
pub struct RegionSpec {
    /// `Some(name)` for `@name:`; the position is then output-local.
    pub output: Option<String>,
    /// Global logical coordinates when `output` is `None`, otherwise output-local.
    pub rect: Rect,
}

impl RegionSpec {
    /// Parse `WxH+X+Y` or `@output:WxH+X+Y`. Trailing text after the geometry is ignored, so a
    /// helper can append a title; leading and trailing whitespace is allowed.
    pub fn parse(line: &str) -> Result<Self, String> {
        let line = line.trim();
        let (output, rest) = match line.strip_prefix('@') {
            Some(rest) => match rest.split_once(':') {
                Some((name, rest)) => (Some(name.trim().to_string()), rest),
                None => {
                    return Err(format!(
                        "'{line}' has '@output:' without the ':' before the geometry"
                    ))
                }
            },
            None => (None, line),
        };

        // Geometry: WxH followed by two signed terms. Parsed by hand so that negative
        // positions (`800x600-100+50`) need no regular expression.
        let bad = |what: &str| format!("'{line}' is not WxH+X+Y: {what}");
        let (size, rest) = rest
            .split_once('x')
            .ok_or_else(|| bad("missing 'x' between width and height"))?;
        let width: f64 = size
            .trim()
            .parse()
            .map_err(|_| bad(format!("width '{size}' is not a number").as_str()))?;
        let (height, rest) = split_number(rest).ok_or_else(|| bad("height is missing"))?;
        let (x, rest) = split_number(rest).ok_or_else(|| bad("the x position is missing"))?;
        let (y, _) = split_number(rest).ok_or_else(|| bad("the y position is missing"))?;
        if width <= 0.0 || height <= 0.0 {
            return Err(bad("width and height must be positive"));
        }
        if !(width.is_finite() && height.is_finite() && x.is_finite() && y.is_finite()) {
            return Err(bad("a number is not finite"));
        }
        Ok(Self {
            output,
            rect: Rect::new(x, y, width, height),
        })
    }

    /// Place the region on the current layout: output-local positions are offset by their
    /// output's origin. Fails when a named output does not exist right now.
    pub fn resolve(&self, layout: &OutputLayout) -> Result<Rect, String> {
        match &self.output {
            None => Ok(self.rect),
            Some(name) => {
                let output = layout
                    .find_by_name(name)
                    .ok_or_else(|| format!("region names output '{name}', which does not exist"))?;
                Ok(Rect::new(
                    output.logical_rect.x + self.rect.x,
                    output.logical_rect.y + self.rect.y,
                    self.rect.width,
                    self.rect.height,
                ))
            }
        }
    }
}

/// Parse one signed number from the front of `text`, returning it and the rest. The number may
/// start with `+` or `-`; exactly one such number is read.
fn split_number(text: &str) -> Option<(f64, &str)> {
    let text = text.trim_start();
    let mut end = 0;
    let bytes = text.as_bytes();
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end = 1;
    }
    while matches!(bytes.get(end), Some(b) if b.is_ascii_digit()) {
        end += 1;
    }
    // At least one digit after an optional sign.
    let digits = bytes
        .get(..end)
        .unwrap_or(&[])
        .iter()
        .filter(|b| b.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    // A '.' or a second sign ends the number; what follows may be a title.
    let (number, rest) = text.split_at(end);
    let value: f64 = number.parse().ok()?;
    Some((value, rest))
}

/// Parse a whole stdin-style input: one region per line, `#` comments and blank lines skipped.
pub fn parse_regions(text: &str) -> Result<Vec<RegionSpec>, String> {
    let mut specs = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        specs.push(RegionSpec::parse(line).map_err(|e| format!("line {}: {e}", index + 1))?);
    }
    Ok(specs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Output, OutputId};

    fn layout() -> OutputLayout {
        OutputLayout::new(vec![
            Output {
                id: OutputId(1),
                name: "HDMI-A-1".into(),
                logical_rect: Rect::new(1920.0, 0.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
            Output {
                id: OutputId(2),
                name: "eDP-1".into(),
                logical_rect: Rect::new(3840.0, 0.0, 1920.0, 1080.0),
                physical_size: (1920, 1080),
                integer_scale: 1,
                preferred_scale_120: Some(120),
                transform_raw: 0,
            },
        ])
    }

    #[test]
    fn plain_and_output_local_geometry() {
        let r = RegionSpec::parse("800x600+100+50").unwrap();
        assert_eq!(r.output, None);
        assert_eq!(r.rect, Rect::new(100.0, 50.0, 800.0, 600.0));
        assert_eq!(r.resolve(&layout()).unwrap(), r.rect, "global stays global");

        let r = RegionSpec::parse("@eDP-1:800x600+100+50").unwrap();
        assert_eq!(r.output.as_deref(), Some("eDP-1"));
        assert_eq!(
            r.resolve(&layout()).unwrap(),
            Rect::new(3940.0, 50.0, 800.0, 600.0),
            "output-local is offset by the output's origin"
        );

        let r = RegionSpec::parse("  @HDMI-A-1:100x50-30-40 # a window title").unwrap();
        assert_eq!(
            r.resolve(&layout()).unwrap(),
            Rect::new(1890.0, -40.0, 100.0, 50.0)
        );
    }

    #[test]
    fn bad_lines_are_named() {
        for line in [
            "",
            "not a region",
            "800+600+1+2",
            "800x600",
            "800x600+100",
            "x600+1+2",
            "@nooutput:10x10+0+0", // parses; resolution fails
            "0x600+1+2",
            "800x-5+1+2",
            "@eDP-1 800x600+0+0",
        ] {
            let result = RegionSpec::parse(line);
            if line == "@nooutput:10x10+0+0" {
                assert!(result.is_ok(), "{line} parses and fails later");
                assert!(result.unwrap().resolve(&layout()).is_err(), "{line}");
            } else {
                assert!(result.is_err(), "{line} must not parse: {result:?}");
            }
        }
    }

    #[test]
    fn a_whole_stdin_is_parsed_with_comments() {
        let specs = parse_regions(
            "# windows of today\n800x600+100+50\n\n@eDP-1:100x100+10+10  # librefox\n",
        )
        .unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[1].output.as_deref(), Some("eDP-1"));

        assert!(parse_regions("800x600+1+2\nbroken\n").is_err());
    }
}
