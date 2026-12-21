// Package pvprofile lets PV arm the next PHP requests on one project through
// the worker's private Caddy admin socket.
package pvprofile

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"strconv"
	"sync"
	"sync/atomic"
	"time"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/caddyconfig/caddyfile"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

func init() {
	caddy.RegisterModule(matcher{})
	caddy.RegisterModule(admin{})
}

type matcher struct {
	Project string `json:"project"`
	site    *site
}

func (matcher) CaddyModule() caddy.ModuleInfo {
	return caddy.ModuleInfo{ID: "http.matchers.pv_profile", New: func() caddy.Module { return new(matcher) }}
}

func (m *matcher) UnmarshalCaddyfile(d *caddyfile.Dispenser) error {
	for d.Next() {
		if !d.AllArgs(&m.Project) || m.Project == "" {
			return d.ArgErr()
		}
	}
	return nil
}

type plan struct {
	ID       string `json:"id"`
	Project  string `json:"project"`
	Method   string `json:"method"`
	Path     string `json:"path"`
	Limit    uint32 `json:"limit"`
	Seconds  uint32 `json:"seconds"`
	Metrics  string `json:"metrics"`
	Builtins bool   `json:"builtins"`
}

type status struct {
	ID       string `json:"id"`
	Admitted uint32 `json:"admitted"`
	Pending  uint32 `json:"pending"`
	Active   bool   `json:"active"`
}

type capture struct {
	plan     plan
	status   status
	deadline time.Time
	site     *site
}

type site struct {
	references int
	current    atomic.Pointer[capture]
}

// Caddy provisions the replacement config before cleaning up the previous
// one. Share the site and its budget while either config serves requests.
var (
	mu       sync.Mutex
	sites    = make(map[string]*site)
	captures = make(map[string]*capture)
)

func (m *matcher) Provision(ctx caddy.Context) error {
	mu.Lock()
	if sites[m.Project] == nil {
		sites[m.Project] = new(site)
	}
	m.site = sites[m.Project]
	m.site.references++
	mu.Unlock()

	if directory := os.Getenv("PV_SPX_DIRECTORY"); directory != "" {
		return registerFiles(ctx, directory)
	}
	return nil
}

func (m *matcher) Cleanup() error {
	mu.Lock()
	defer mu.Unlock()
	m.site.references--
	if m.site.references == 0 {
		delete(sites, m.Project)
		if c := m.site.current.Load(); c != nil {
			c.stop()
		}
	}
	return nil
}

func (m *matcher) MatchWithError(r *http.Request) (bool, error) {
	c := m.site.current.Load()
	if c == nil {
		return false, nil
	}
	if !time.Now().Before(c.deadline) {
		mu.Lock()
		c.stop()
		mu.Unlock()
		return false, nil
	}
	if c.plan.Method != "" {
		original := r.Context().Value(caddyhttp.OriginalRequestCtxKey).(http.Request)
		// Compare the path as sent. A literal slash differs from %2F.
		if original.Method != c.plan.Method || original.URL.EscapedPath() != c.plan.Path {
			return false, nil
		}
	}

	// php_server also serves static files and redirects. Only its php handler
	// expands the env placeholders, in arbitrary order, after URL rewriting.
	// One reservation supplies all four values, even if a key is read twice.
	ctx := r.Context()
	values := sync.OnceValue(func() variables { return c.admit(ctx) })
	repl := ctx.Value(caddy.ReplacerCtxKey).(*caddy.Replacer)
	repl.Map(func(key string) (any, bool) {
		switch key {
		case "pv.profile.id":
			return values().id, true
		case "pv.profile.index":
			return values().index, true
		case "pv.profile.metrics":
			return values().metrics, true
		case "pv.profile.builtins":
			return values().builtins, true
		}
		return nil, false
	})
	return true, nil
}

type variables struct {
	id, index, metrics, builtins string
}

func (c *capture) admit(ctx context.Context) variables {
	mu.Lock()
	defer mu.Unlock()
	if !c.active(time.Now()) {
		return variables{}
	}
	c.status.Admitted++
	c.status.Pending++
	if c.status.Admitted == c.plan.Limit {
		c.stop()
	}
	context.AfterFunc(ctx, func() {
		mu.Lock()
		c.status.Pending--
		mu.Unlock()
	})
	builtins := "0"
	if c.plan.Builtins {
		builtins = "1"
	}
	return variables{c.plan.ID, strconv.FormatUint(uint64(c.status.Admitted), 10), c.plan.Metrics, builtins}
}

// Called with mu held, like stop. A retry for a closed capture must never
// disarm its successor on the same site.
func (c *capture) active(now time.Time) bool {
	if !now.Before(c.deadline) {
		c.stop()
	}
	return c.status.Active
}

func (c *capture) stop() {
	if c.status.Active {
		c.site.current.Store(nil)
		c.status.Active = false
	}
}

type admin struct{}

func (admin) CaddyModule() caddy.ModuleInfo {
	return caddy.ModuleInfo{ID: "admin.api.pv_profile", New: func() caddy.Module { return new(admin) }}
}

func (admin) Routes() []caddy.AdminRoute {
	return []caddy.AdminRoute{{Pattern: "/pv/profile", Handler: caddy.AdminHandlerFunc(control)}}
}

var (
	idPattern     = regexp.MustCompile("^[0-9a-f]{32}$")
	methodPattern = regexp.MustCompile("^[A-Z]+$")
)

func (p plan) valid() bool {
	if !idPattern.MatchString(p.ID) || p.Project == "" || p.Metrics == "" || p.Seconds == 0 || p.Seconds > 300 {
		return false
	}
	if p.Method == "" {
		return p.Path == ""
	}
	path, err := url.ParseRequestURI(p.Path)
	return methodPattern.MatchString(p.Method) && err == nil && path.EscapedPath() == p.Path && path.Path != "*"
}

func control(w http.ResponseWriter, r *http.Request) error {
	if _, ok := r.Context().Value(http.LocalAddrContextKey).(*net.UnixAddr); !ok {
		w.WriteHeader(http.StatusNotFound)
		return nil
	}
	var p plan
	switch r.Method {
	case http.MethodPost:
		body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 16<<10))
		if err != nil || json.Unmarshal(body, &p) != nil || !p.valid() {
			w.WriteHeader(http.StatusBadRequest)
			return nil
		}
	case http.MethodGet, http.MethodDelete:
		p.ID = r.URL.Query().Get("id")
	default:
		w.WriteHeader(http.StatusMethodNotAllowed)
		return nil
	}

	s, code := update(r.Method, p)
	if code != http.StatusOK {
		w.WriteHeader(code)
		return nil
	}
	w.Header().Set("Content-Type", "application/json")
	return json.NewEncoder(w).Encode(s)
}

// Retain final counts for daemon polling and retries. Reclaim the oldest
// finished entry only under pressure, never one with PHP requests in flight.
const maxCaptures = 1024

func update(method string, p plan) (status, int) {
	mu.Lock()
	defer mu.Unlock()
	now := time.Now()
	c := captures[p.ID]
	if method != http.MethodPost {
		if c == nil {
			return status{}, http.StatusNotFound
		}
		if method == http.MethodDelete || !now.Before(c.deadline) {
			c.stop()
		}
		return c.status, http.StatusOK
	}

	s := sites[p.Project]
	if s == nil {
		return status{}, http.StatusNotFound
	}
	if current := s.current.Load(); c != nil || (current != nil && current.active(now)) {
		return status{}, http.StatusConflict
	}
	if len(captures) >= maxCaptures {
		var oldest *capture
		for _, previous := range captures {
			if !previous.active(now) && previous.status.Pending == 0 &&
				(oldest == nil || previous.deadline.Before(oldest.deadline)) {
				oldest = previous
			}
		}
		if oldest == nil {
			return status{}, http.StatusServiceUnavailable
		}
		delete(captures, oldest.status.ID)
	}
	c = &capture{
		plan: p, site: s, deadline: now.Add(time.Duration(p.Seconds) * time.Second),
		status: status{ID: p.ID, Active: true},
	}
	captures[p.ID] = c
	s.current.Store(c)
	return c.status, http.StatusOK
}
