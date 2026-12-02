package httpclient

import (
	"context"
	"errors"
	"io"
	"net/http"
	"strings"
	"testing"

	"github.com/rs/zerolog"
	"go.mau.fi/util/exhttp"

	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
)

type stubClient struct {
	platform    types.Platform
	log         zerolog.Logger
	cookies     *cookies.Cookies
	updatedHost string
}

func (s *stubClient) GetPlatform() types.Platform   { return s.platform }
func (s *stubClient) GetLogger() *zerolog.Logger    { return &s.log }
func (s *stubClient) GetCookies() *cookies.Cookies  { return s.cookies }
func (s *stubClient) GetEndpoint(name string) string { return "" }
func (s *stubClient) IsAuthenticated() bool         { return true }
func (s *stubClient) SetFacebookWebHost(host string) {
	s.updatedHost = host
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(req *http.Request) (*http.Response, error) {
	return f(req)
}

func TestFetchPageDataPreservesCookiesAcrossFacebookSubdomainRedirect(t *testing.T) {
	jar := &cookies.Cookies{Platform: types.Facebook}
	jar.UpdateValues(map[cookies.MetaCookieName]string{
		cookies.FBCookieCUser: "12345",
		cookies.FBCookieXS:    "secret-xs",
		cookies.MetaCookieDatr: "datr-val",
	})
	parent := &stubClient{
		platform: types.Facebook,
		log:      zerolog.Nop(),
		cookies:  jar,
	}
	hc := NewHTTPClient(parent, NewConfigs(parent), exhttp.ClientSettings{})

	var seenHosts []string
	var redirectedCookie string
	hc.SetTransportOverride(roundTripFunc(func(req *http.Request) (*http.Response, error) {
		seenHosts = append(seenHosts, req.URL.Hostname())
		switch req.URL.Hostname() {
		case "www.facebook.com":
			if req.Header.Get("Cookie") == "" {
				t.Fatalf("initial request missing Cookie header")
			}
			h := make(http.Header)
			h.Set("Location", "https://web.facebook.com/messages")
			h.Add("Set-Cookie", "wd=1280x720; Path=/; Domain=.facebook.com")
			return &http.Response{
				StatusCode: http.StatusFound,
				Header:     h,
				Body:       io.NopCloser(strings.NewReader("")),
				Request:    req,
			}, nil
		case "web.facebook.com":
			redirectedCookie = req.Header.Get("Cookie")
			if !strings.Contains(redirectedCookie, "c_user=12345") || !strings.Contains(redirectedCookie, "xs=secret-xs") {
				h := make(http.Header)
				h.Set("Location", "https://web.facebook.com/login.php?next=https%3A%2F%2Fweb.facebook.com%2Fmessages")
				return &http.Response{
					StatusCode: http.StatusFound,
					Header:     h,
					Body:       io.NopCloser(strings.NewReader("")),
					Request:    req,
				}, nil
			}
			return &http.Response{
				StatusCode: http.StatusOK,
				Header:     make(http.Header),
				Body:       io.NopCloser(strings.NewReader("<html>ok</html>")),
				Request:    req,
			}, nil
		default:
			t.Fatalf("unexpected host: %s", req.URL.Hostname())
			return nil, nil
		}
	}))

	body, err := hc.fetchPageData(context.Background(), "https://www.facebook.com/messages")
	if err != nil {
		t.Fatalf("expected redirect to succeed, got error: %v", err)
	}
	if string(body) != "<html>ok</html>" {
		t.Fatalf("unexpected body: %q", string(body))
	}
	if len(seenHosts) != 2 || seenHosts[0] != "www.facebook.com" || seenHosts[1] != "web.facebook.com" {
		t.Fatalf("unexpected hosts sequence: %v", seenHosts)
	}
	if !strings.Contains(redirectedCookie, "wd=1280x720") {
		t.Fatalf("expected Set-Cookie from redirect hop to be included, got %q", redirectedCookie)
	}
	if parent.updatedHost != "web.facebook.com" {
		t.Fatalf("expected canonical Facebook host to update to web.facebook.com, got %q", parent.updatedHost)
	}
}

func TestCheckHTTPRedirectDoesNotLeakCookiesOffMetaDomain(t *testing.T) {
	jar := &cookies.Cookies{Platform: types.Facebook}
	jar.UpdateValues(map[cookies.MetaCookieName]string{
		cookies.FBCookieCUser: "12345",
		cookies.FBCookieXS:    "secret-xs",
	})
	parent := &stubClient{
		platform: types.Facebook,
		log:      zerolog.Nop(),
		cookies:  jar,
	}
	hc := NewHTTPClient(parent, NewConfigs(parent), exhttp.ClientSettings{})

	var externalCookie string
	hc.SetTransportOverride(roundTripFunc(func(req *http.Request) (*http.Response, error) {
		switch req.URL.Hostname() {
		case "www.facebook.com":
			h := make(http.Header)
			h.Set("Location", "https://example.com/landing")
			return &http.Response{
				StatusCode: http.StatusFound,
				Header:     h,
				Body:       io.NopCloser(strings.NewReader("")),
				Request:    req,
			}, nil
		case "example.com":
			externalCookie = req.Header.Get("Cookie")
			return &http.Response{
				StatusCode: http.StatusOK,
				Header:     make(http.Header),
				Body:       io.NopCloser(strings.NewReader("ok")),
				Request:    req,
			}, nil
		default:
			t.Fatalf("unexpected host: %s", req.URL.Hostname())
			return nil, nil
		}
	}))

	_, err := hc.fetchPageData(context.Background(), "https://www.facebook.com/messages")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if externalCookie != "" {
		t.Fatalf("expected no Cookie header sent to external domain, got %q", externalCookie)
	}
}

func TestCheckHTTPRedirectStillDetectsInvalidatedLoginRedirect(t *testing.T) {
	jar := &cookies.Cookies{Platform: types.Facebook}
	jar.UpdateValues(map[cookies.MetaCookieName]string{
		cookies.FBCookieCUser: "12345",
		cookies.FBCookieXS:    "expired-xs",
	})
	parent := &stubClient{
		platform: types.Facebook,
		log:      zerolog.Nop(),
		cookies:  jar,
	}
	hc := NewHTTPClient(parent, NewConfigs(parent), exhttp.ClientSettings{})
	hc.SetTransportOverride(roundTripFunc(func(req *http.Request) (*http.Response, error) {
		h := make(http.Header)
		if req.URL.Hostname() == "www.facebook.com" {
			h.Set("Location", "https://web.facebook.com/messages")
		} else {
			h.Set("Location", "https://web.facebook.com/login.php?next=https%3A%2F%2Fweb.facebook.com%2Fmessages")
		}
		return &http.Response{
			StatusCode: http.StatusFound,
			Header:     h,
			Body:       io.NopCloser(strings.NewReader("")),
			Request:    req,
		}, nil
	}))

	_, err := hc.fetchPageData(context.Background(), "https://www.facebook.com/messages")
	if !errors.Is(err, ErrTokenInvalidated) {
		t.Fatalf("expected ErrTokenInvalidated, got %v", err)
	}
}
