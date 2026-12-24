package pvprofile

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
	_ "github.com/caddyserver/caddy/v2/modules/caddyhttp/encode/gzip"
	_ "github.com/caddyserver/caddy/v2/modules/caddyhttp/fileserver"
	_ "github.com/caddyserver/caddy/v2/modules/filestorage"
)

func TestWorkerStaticFiles(t *testing.T) {
	home := t.TempDir()
	root := filepath.Join(home, "public")
	directory := filepath.Join(home, ".pv", "profiles")
	if err := os.Mkdir(filepath.Dir(directory), 0700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PV_SPX_DIRECTORY", directory)
	// Provision before the first recording and before any links exist.
	config := fmt.Sprintf(`{
        "admin":{"disabled":true,"config":{"persist":false}},
        "storage":{"module":"file_system","root":%q},
        "apps":{"tls":{"disable_storage_clean":true},"http":{"servers":{"worker":{"routes":[
            {"match":[{"pv_profile":{"project":"shop.test"}}]},
            {"handle":[{"handler":"file_server","root":%q,"fs":"pv_public","precompressed":{"gzip":{}}}]}
        ]}}}}
    }`, home, root)
	if err := caddy.Load([]byte(config), true); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := caddy.Stop(); err != nil {
			t.Error(err)
		}
	})
	app, err := caddy.ActiveContext().App("http")
	if err != nil {
		t.Fatal(err)
	}
	worker := app.(*caddyhttp.App).Servers["worker"]
	// On case-insensitive volumes the store can have different on-disk casing.
	if _, err := os.Stat(filepath.Join(home, ".PV")); err == nil {
		directory = filepath.Join(home, ".pv", "PROFILES")
	}
	report := filepath.Join(directory, "capture", "report.json")
	asset := filepath.Join(directory+"-assets", "logo.svg")
	for name, body := range map[string]string{
		report:                          "private",
		asset:                           "public",
		filepath.Join(root, "main.css"): "public",
	} {
		if err := os.MkdirAll(filepath.Dir(name), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(name, []byte(body), 0600); err != nil {
			t.Fatal(err)
		}
	}
	for link, target := range map[string]string{
		"file":        report,
		"alias":       "../.pv/profiles",
		"parent":      filepath.Dir(directory),
		"index.html":  report,
		"main.css.gz": report,
		"logo":        asset,
	} {
		if err := os.Symlink(target, filepath.Join(root, link)); err != nil {
			t.Fatal(err)
		}
	}
	for _, test := range []struct {
		path string
		code int
		body string
	}{
		{"/file", 404, ""},
		{"/alias/capture/report.json", 404, ""},
		{"/parent/profiles/capture/report.json", 404, ""},
		{"/", 404, ""},
		{"/main.css.gz", 404, ""},
		{"/main.css", 200, "public"},
		{"/logo", 200, "public"},
	} {
		r := httptest.NewRequest(http.MethodGet, test.path, nil)
		r.Header.Set("Accept-Encoding", "gzip")
		w := httptest.NewRecorder()
		worker.ServeHTTP(w, r)
		if w.Code != test.code || w.Body.String() != test.body {
			t.Errorf("%s: got %d %q, want %d %q", test.path, w.Code, w.Body.String(), test.code, test.body)
		}
	}
}
