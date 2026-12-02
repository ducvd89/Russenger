package messagix

import (
	"testing"

	"github.com/rs/zerolog"

	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/endpoints"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
)

func TestSetFacebookWebHostUpdatesClientEndpointsWithoutMutatingDefaults(t *testing.T) {
	cli := NewClient(&cookies.Cookies{Platform: types.Facebook}, zerolog.Nop(), &Config{})
	cli.SetFacebookWebHost("web.facebook.com")

	if got := cli.GetEndpoint("host"); got != "web.facebook.com" {
		t.Fatalf("expected host web.facebook.com, got %q", got)
	}
	if got := cli.GetEndpoint("base_url"); got != "https://web.facebook.com" {
		t.Fatalf("expected base_url https://web.facebook.com, got %q", got)
	}
	if got := cli.GetEndpoint("graphql"); got != "https://web.facebook.com/api/graphql/" {
		t.Fatalf("expected graphql endpoint on web.facebook.com, got %q", got)
	}
	if got := cli.socket.GetOrigin(); got != "https://web.facebook.com" {
		t.Fatalf("expected socket origin https://web.facebook.com, got %q", got)
	}
	if got := endpoints.FacebookEndpoints["host"]; got != "www.facebook.com" {
		t.Fatalf("default FacebookEndpoints was mutated: %q", got)
	}
}
