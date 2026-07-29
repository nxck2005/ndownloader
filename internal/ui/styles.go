package ui

import "github.com/charmbracelet/lipgloss"

// styles are built from an explicit renderer rather than from package-level
// lipgloss globals. The default renderer sniffs its colour profile from
// os.Stdout at init, which would make the rendering tests depend on whether the
// suite happened to run under a terminal.
//
// Nothing here may be load-bearing. Under NO_COLOR, TERM=dumb, or a redirected
// stdout the profile degrades and colour silently disappears, so every
// distinction the UI draws must also exist in the text: states are spelled out,
// the selected row carries a marker, and errors carry a prefix.
type styles struct {
	title    lipgloss.Style
	rule     lipgloss.Style
	dim      lipgloss.Style
	bad      lipgloss.Style
	good     lipgloss.Style
	caption  lipgloss.Style
	selected lipgloss.Style
	clip     lipgloss.Style
}

func newStyles(r *lipgloss.Renderer) styles {
	return styles{
		title:    r.NewStyle().Bold(true),
		rule:     r.NewStyle().Foreground(lipgloss.AdaptiveColor{Light: "246", Dark: "240"}),
		dim:      r.NewStyle().Foreground(lipgloss.AdaptiveColor{Light: "245", Dark: "243"}),
		bad:      r.NewStyle().Foreground(lipgloss.AdaptiveColor{Light: "160", Dark: "203"}),
		good:     r.NewStyle().Foreground(lipgloss.AdaptiveColor{Light: "28", Dark: "78"}),
		caption:  r.NewStyle().Italic(true).Foreground(lipgloss.AdaptiveColor{Light: "245", Dark: "243"}),
		selected: r.NewStyle().Bold(true),
		clip:     r.NewStyle(),
	}
}

// truncate cuts a composed line to the terminal width. It must be ANSI-aware:
// a line that overflows wraps inside the alt screen and shifts every row below
// it, so one long filename skews the whole frame.
func (s styles) truncate(line string, width int) string {
	if width <= 0 {
		return ""
	}
	return s.clip.MaxWidth(width).Render(line)
}
