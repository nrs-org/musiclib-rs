//go:build tools

package tools

// gomobile bind needs these in the module graph.
import (
	_ "golang.org/x/mobile/bind"
)
