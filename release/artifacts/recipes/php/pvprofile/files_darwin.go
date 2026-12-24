package pvprofile

import (
	"bytes"
	"os"
	"syscall"
	"unsafe"
)

func openedPath(file *os.File) (string, error) {
	// SAFETY: F_GETPATH writes a NUL-terminated path of at most MAXPATHLEN
	// bytes. The buffer is live throughout the synchronous fcntl call.
	var path [1024]byte
	_, _, err := syscall.Syscall(syscall.SYS_FCNTL, file.Fd(), syscall.F_GETPATH, uintptr(unsafe.Pointer(&path[0])))
	if err != 0 {
		return "", err
	}
	return string(path[:bytes.IndexByte(path[:], 0)]), nil
}
