package pvprofile

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"slices"
	"strconv"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/caddyconfig/caddyfile"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

func project(t testing.TB, name string) *matcher {
	t.Helper()
	m := new(matcher)
	if err := m.UnmarshalCaddyfile(caddyfile.NewTestDispenser("pv_profile " + name)); err != nil {
		t.Fatal(err)
	}
	if err := m.Provision(caddy.Context{}); err != nil {
		t.Fatal(err)
	}
	return m
}

func command(t testing.TB, method string, p plan, want int) status {
	t.Helper()
	body, err := json.Marshal(p)
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.WithValue(t.Context(), http.LocalAddrContextKey, &net.UnixAddr{Net: "unix"})
	req := httptest.NewRequestWithContext(ctx, method, "/pv/profile?id="+p.ID, bytes.NewReader(body))
	w := httptest.NewRecorder()
	if err := control(w, req); err != nil || w.Code != want {
		t.Fatalf("%s %+v: got HTTP %d, %v; want %d", method, p, w.Code, err, want)
	}
	var response status
	if w.Code == http.StatusOK {
		if err := json.Unmarshal(w.Body.Bytes(), &response); err != nil {
			t.Fatal(err)
		}
	}
	return response
}

func request(ctx context.Context, method, uri string) (*http.Request, *caddy.Replacer) {
	r := httptest.NewRequestWithContext(ctx, method, uri, nil)
	repl := caddy.NewReplacer()
	return caddyhttp.PrepareRequest(r, repl, nil, &caddyhttp.Server{}), repl
}

func newPlan(t testing.TB) plan {
	t.Helper()
	p := plan{ID: "deadbeef0123456789abcdef01234567", Project: "shop.test", Seconds: 300, Metrics: "wt,zm"}
	t.Cleanup(func() {
		mu.Lock()
		clear(captures)
		mu.Unlock()
	})
	return p
}

func TestPrivateControl(t *testing.T) {
	p := newPlan(t)
	command(t, "POST", p, 404)
	m := project(t, p.Project)
	defer m.Cleanup()
	for _, invalid := range []func(*plan){
		func(p *plan) { p.ID = "not-a-capture" },
		func(p *plan) { p.Seconds = 0 },
		func(p *plan) { p.Seconds = 301 },
		func(p *plan) { p.Path = "/checkout" },
		func(p *plan) { p.Method, p.Path = "post", "/checkout" },
		func(p *plan) { p.Method, p.Path = "POST", "/checkout?q=1" },
		func(p *plan) { p.Method, p.Path = "GET", "/café" },
		func(p *plan) { p.Method, p.Path = "GET", "/bad%XZ" },
		func(p *plan) { p.Method, p.Path = "POST", "/checkout\u00a0now" },
	} {
		bad := p
		invalid(&bad)
		command(t, "POST", bad, 400)
	}
	command(t, "GET", p, 404)
	command(t, "DELETE", p, 404)
	command(t, "POST", p, 200)
	ctx := context.WithValue(t.Context(), http.LocalAddrContextKey, &net.TCPAddr{})
	req := httptest.NewRequestWithContext(ctx, "DELETE", "/pv/profile?id="+p.ID, nil)
	w := httptest.NewRecorder()
	if err := control(w, req); err != nil || w.Code != 404 || !command(t, "GET", p, 200).Active {
		t.Fatal(w.Code, err)
	}
}

func TestProjectRouteAndReload(t *testing.T) {
	p := newPlan(t)
	p.Limit, p.Method, p.Path, p.Builtins = 2, "POST", "/checkout%2Fpay", true
	m := project(t, p.Project)
	other := project(t, "other.test")
	defer other.Cleanup()
	r, repl := request(t.Context(), "POST", p.Path+"?SPX_ENABLED=1")
	r.Header.Set("PV-SPX-ID", p.ID)
	r.Header.Set("Cookie", "SPX_ENABLED=1")
	if ok, _ := m.MatchWithError(r); ok {
		t.Fatal("client activated profiling")
	}
	if got := command(t, "POST", p, 200); got != (status{ID: p.ID, Active: true}) {
		t.Fatal(got)
	}
	duplicate := p
	duplicate.Project = other.Project
	command(t, "POST", duplicate, 409)
	duplicate = p
	duplicate.ID = "abababababababababababababababab"
	command(t, "POST", duplicate, 409)
	if ok, _ := other.MatchWithError(r); ok {
		t.Fatal("another project used the capture")
	}
	for _, input := range [][2]string{
		{"POST", "/Checkout%2Fpay"}, {"GET", p.Path}, {"POST", p.Path + "/"},
		{"POST", "/checkout/pay"}, {"POST", "/checkout%2fpay"},
	} {
		miss, _ := request(t.Context(), input[0], input[1])
		if ok, _ := m.MatchWithError(miss); ok {
			t.Fatal(input)
		}
	}
	r.URL.Path = "/index.php"
	for range 2 {
		if ok, _ := m.MatchWithError(r); !ok {
			t.Fatal("original request did not match")
		}
	}
	if got := command(t, "GET", p, 200); got.Admitted != 0 {
		t.Fatal("routing without PHP consumed a slot", got)
	}
	if got := repl.ReplaceKnown("{pv.profile.metrics}:{pv.profile.index}:{pv.profile.id}:{pv.profile.builtins}:{pv.profile.index}", ""); got != "wt,zm:1:"+p.ID+":1:1" {
		t.Fatal(got)
	}

	reloaded := project(t, p.Project)
	defer reloaded.Cleanup()
	m.Cleanup()
	r, repl = request(t.Context(), "POST", p.Path)
	if ok, _ := reloaded.MatchWithError(r); !ok || repl.ReplaceKnown("{pv.profile.index}", "") != "2" {
		t.Fatal("reload reset the budget")
	}
	if got := command(t, "GET", p, 200); got != (status{ID: p.ID, Admitted: 2, Pending: 2}) {
		t.Fatal(got)
	}
	if ok, _ := reloaded.MatchWithError(r); ok {
		t.Fatal("budget exceeded")
	}
}

func TestStopAndExpiry(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		p := newPlan(t)
		m := project(t, p.Project)
		command(t, "POST", p, 200)
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		r, repl := request(ctx, "GET", "/")
		m.MatchWithError(r)
		if repl.ReplaceKnown("{pv.profile.builtins}", "") != "0" {
			t.Fatal("unexpected built-ins")
		}
		late, waiting := request(ctx, "GET", "/late")
		m.MatchWithError(late)
		want := status{ID: p.ID, Admitted: 1, Pending: 1}
		if got := command(t, "DELETE", p, 200); got != want {
			t.Fatal(got)
		}
		if waiting.ReplaceKnown("{pv.profile.id}", "") != "" {
			t.Fatal("admitted after stop")
		}
		cancel()
		synctest.Wait()
		want.Pending = 0
		next := p
		next.ID = "11111111111111111111111111111111"
		command(t, "POST", next, 200)
		if got := command(t, "DELETE", p, 200); got != want {
			t.Fatal(got)
		}
		r, repl = request(t.Context(), "GET", "/")
		m.MatchWithError(r)
		time.Sleep(300 * time.Second)
		if repl.ReplaceKnown("{pv.profile.id}", "") != "" {
			t.Fatal("admitted after expiry")
		}
		if got := command(t, "GET", next, 200); got != (status{ID: next.ID}) {
			t.Fatal(got)
		}
		m.Cleanup()
		next.ID = "22222222222222222222222222222222"
		command(t, "POST", next, 404)
	})
}

func TestConcurrentRequests(t *testing.T) {
	p := newPlan(t)
	p.Limit = 17
	m := project(t, p.Project)
	defer m.Cleanup()
	command(t, "POST", p, 200)
	var group sync.WaitGroup
	start := make(chan struct{})
	indices := make([]int, 100)
	for i := range indices {
		group.Go(func() {
			r, repl := request(t.Context(), "GET", "/")
			<-start
			if ok, _ := m.MatchWithError(r); ok {
				if value := repl.ReplaceKnown("{pv.profile.index}", ""); value != "" {
					indices[i], _ = strconv.Atoi(value)
				}
			}
		})
	}
	close(start)
	group.Wait()
	slices.Sort(indices)
	for i, index := range indices {
		if index != max(0, i+1-len(indices)+int(p.Limit)) {
			t.Fatal(indices)
		}
	}
	if got := command(t, "DELETE", p, 200); got.Admitted != p.Limit {
		t.Fatal(got)
	}
}

func TestBoundedHistory(t *testing.T) {
	p := newPlan(t)
	m := project(t, p.Project)
	defer m.Cleanup()
	first := p
	command(t, "POST", p, 200)
	command(t, "DELETE", p, 200)
	for i := range maxCaptures {
		p.ID = fmt.Sprintf("%032x", i)
		command(t, "POST", p, 200)
		command(t, "DELETE", p, 200)
	}
	command(t, "GET", first, 404)
	command(t, "GET", p, 200)
}

func BenchmarkIdle(b *testing.B) {
	m := project(b, "shop.test")
	defer m.Cleanup()
	r, _ := request(b.Context(), "GET", "/")
	b.Run("Matcher", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if matched, _ := m.MatchWithError(r); matched {
				b.Fatal("unexpected capture")
			}
		}
	})
	fallback := caddyhttp.HandlerFunc(func(http.ResponseWriter, *http.Request) error { return nil })
	plain := caddyhttp.Route{}
	profile := caddyhttp.Route{MatcherSets: caddyhttp.MatcherSets{{m}}}
	for name, routes := range map[string]caddyhttp.RouteList{
		"Baseline": {plain},
		"Disabled": {profile, plain},
	} {
		b.Run(name, func(b *testing.B) {
			handler := routes.Compile(fallback)
			b.ReportAllocs()
			for b.Loop() {
				if err := handler.ServeHTTP(nil, r); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
