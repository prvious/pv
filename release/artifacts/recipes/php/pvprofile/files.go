package pvprofile

import (
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"

	"github.com/caddyserver/caddy/v2"
)

type publicFiles struct {
	parent string
	store  string
}

// Workers share PV's profile store. Only file_server selects this filesystem,
// so PHP routing does no extra work when checking try_files.
func registerFiles(ctx caddy.Context, directory string) error {
	// The store itself need not exist until the first recording.
	parent, err := os.Open(filepath.Dir(directory))
	if err != nil {
		return err
	}
	defer parent.Close()
	root, err := openedPath(parent)
	if err != nil {
		return err
	}
	ctx.FileSystems().Register("pv_public", publicFiles{root + "/", filepath.Base(directory)})
	return nil
}

func (files publicFiles) Open(name string) (fs.File, error) {
	file, err := os.Open(name)
	if err != nil {
		return nil, err
	}
	// Check the actual descriptor so a symlink swap cannot change the
	// target between validation and serving the file.
	path, err := openedPath(file)
	if err != nil {
		file.Close()
		return nil, fmt.Errorf("verify opened static file: %w", err)
	}
	relative, underParent := strings.CutPrefix(path, files.parent)
	first, _, _ := strings.Cut(relative, "/")
	if underParent && strings.EqualFold(first, files.store) {
		file.Close()
		return nil, fs.ErrNotExist
	}
	return file, nil
}
