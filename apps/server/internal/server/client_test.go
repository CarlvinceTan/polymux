package server

import (
	"encoding/json"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/CarlvinceTan/polymux/apps/server/internal/contract"
	"github.com/CarlvinceTan/polymux/apps/server/internal/store"
	"github.com/MichaelKinsy/PiG/ai"
)

func TestClientHubRelaysToReportingDevice(t *testing.T) {
	var hub clientHub
	if _, err := hub.pick("phone", "home"); err == nil {
		t.Fatal("picked a device before any reported")
	}
	hub.report("phone", contract.ClientState{Platform: "ios", Timezone: "Australia/Sydney", Capabilities: []string{"home", "location"}})
	hub.report("mac", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{"location"}})
	if _, err := hub.pick("phone", "home"); err == nil {
		t.Fatal("picked a device that is not listening")
	}
	phone, _ := hub.attach("phone")
	mac, _ := hub.attach("mac")
	// The sender wins when it allows the connection; otherwise another device that does.
	if id, _ := hub.pick("mac", "location"); id != "mac" {
		t.Fatalf("location went to %q, want the sending mac", id)
	}
	hub.report("mac", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{}})
	if id, err := hub.pick("mac", "location"); err == nil {
		t.Fatalf("location fell back to %q instead of the sending mac", id)
	}
	if id, _ := hub.pick("", "location"); id != "phone" {
		t.Fatalf("routine location went to %q, want the phone", id)
	}
	if id, _ := hub.pick("mac", "home"); id != "phone" {
		t.Fatalf("home went to %q, want the phone", id)
	}
	if _, err := hub.pick("mac", "alarms"); err == nil || !strings.Contains(err.Error(), "Settings > Connections") {
		t.Fatalf("alarms error = %v", err)
	}

	done := make(chan contract.ClientResult)
	go func() {
		result, err := hub.call(t.Context(), "phone", contract.ClientRequest{ID: "r1", Capability: "home", Input: `{"action":"list"}`})
		if err != nil {
			t.Error(err)
		}
		done <- result
	}()
	request := <-phone
	if request.ID != "r1" || request.Capability != "home" {
		t.Fatalf("request = %+v", request)
	}
	if hub.answer("mac", "r1", contract.ClientResult{Output: ptr(`{"forged":true}`)}) {
		t.Fatal("accepted an answer from another device")
	}
	if !hub.answer("phone", "r1", contract.ClientResult{Output: ptr(`{"homes":[]}`)}) {
		t.Fatal("rejected the device's own answer")
	}
	if result := <-done; value(result.Output) != `{"homes":[]}` {
		t.Fatalf("result = %+v", result)
	}
	if hub.answer("phone", "r1", contract.ClientResult{}) {
		t.Fatal("accepted an answer after the call finished")
	}
	select {
	case extra := <-mac:
		t.Fatalf("mac received %+v", extra)
	default:
	}
}

func TestClientConnectionsRequireConsentAndPresence(t *testing.T) {
	var hub clientHub
	state := contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{}}
	hub.report("mac", state)
	stream, _ := hub.attach("mac")
	if len(hub.allowed()) != 0 {
		t.Fatal("connecting a client granted device access")
	}
	if _, err := hub.pick("mac", "location"); err == nil {
		t.Fatal("picked a device without location consent")
	}

	state.Capabilities = []string{"location"}
	hub.report("mac", state)
	if id, err := hub.pick("mac", "location"); err != nil || id != "mac" {
		t.Fatalf("allowed device = %q, %v", id, err)
	}
	hub.detach("mac", stream)
	if len(hub.online()) != 0 {
		t.Fatal("disconnected client is still online")
	}
	if _, err := hub.pick("mac", "location"); err == nil {
		t.Fatal("picked a disconnected device")
	}
	if _, err := hub.call(t.Context(), "mac", contract.ClientRequest{ID: "offline", Capability: "location", Input: `{}`}); err == nil {
		t.Fatal("relayed a request to a disconnected device")
	}

	stream, _ = hub.attach("mac")
	defer hub.detach("mac", stream)
	if id, err := hub.pick("mac", "location"); err != nil || id != "mac" {
		t.Fatalf("reconnected device = %q, %v", id, err)
	}
	state.Capabilities = []string{}
	hub.report("mac", state)
	if len(hub.allowed()) != 0 {
		t.Fatal("revoked connection is still offered to agents")
	}
	if _, err := hub.pick("mac", "location"); err == nil {
		t.Fatal("picked a device after consent was revoked")
	}
}

func TestClientContextNamesDeviceAndLocalTime(t *testing.T) {
	s := &Server{}
	s.clients.report("phone", contract.ClientState{Platform: "ios", Timezone: "Australia/Sydney", Capabilities: []string{"location"}})
	text := "hello"
	m := s.clientContext(t.Context(), store.Work{Trigger: contract.RunTriggerMessage, DeviceID: "phone"}, contract.Message{Parts: []contract.Part{{Kind: contract.PartKindText, Text: &text}}})
	first := value(m.Parts[0].Text)
	for _, want := range []string{"The user sent this from", "(iOS)", "Australia/Sydney", "location"} {
		if !strings.Contains(first, want) {
			t.Fatalf("context %q lacks %q", first, want)
		}
	}
	if s.userZone(store.Work{Trigger: contract.RunTriggerRoutine}) != "Australia/Sydney" {
		t.Fatal("routine turns should fall back to the last device's zone")
	}
}

func ptr(s string) *string { return &s }

// The app decodes capabilities as a list, so an empty report must not come back as null.
func TestReportClientReturnsEmptyList(t *testing.T) {
	s := &Server{}
	w := httptest.NewRecorder()
	s.reportClient(w, httptest.NewRequest("PUT", "/client", strings.NewReader(`{"platform":"macos","timezone":"Asia/Manila","capabilities":[]}`)))
	if w.Code != 200 || !strings.Contains(w.Body.String(), `"capabilities":[]`) {
		t.Fatalf("report = %d %s", w.Code, w.Body)
	}
}

// A network drop can leave the stream looking open, so a silent device must still read as offline.
func TestClientPresenceNeedsCheckIns(t *testing.T) {
	var hub clientHub
	hub.report("phone", contract.ClientState{Platform: "ios", Timezone: "Asia/Manila", Capabilities: []string{"home"}})
	hub.attach("phone")
	if got := hub.online(); len(got) != 1 {
		t.Fatalf("online = %v, want the phone", got)
	}
	hub.devices["phone"].seen = time.Now().Add(-time.Minute)
	if got := hub.online(); len(got) != 0 {
		t.Fatalf("online = %v after missed check-ins", got)
	}
	if _, err := hub.pick("phone", "home"); err == nil {
		t.Fatal("picked a device that stopped checking in")
	}
}

func TestComputerControlNeverFallsBackToAnotherDevice(t *testing.T) {
	var hub clientHub
	allowed := []string{"computer"}
	hub.report("studio", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: allowed})
	hub.report("laptop", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: allowed})
	studio, _ := hub.attach("studio")
	laptop, _ := hub.attach("laptop")
	defer hub.detach("studio", studio)
	defer hub.detach("laptop", laptop)

	if id, err := hub.pick("studio", "computer"); err != nil || id != "studio" {
		t.Fatalf("named device = %q, %v", id, err)
	}
	if _, err := hub.pick("", "computer"); err == nil {
		t.Fatal("computer control picked a device nobody named")
	}
	if _, err := hub.pick("phone", "computer"); err == nil {
		t.Fatal("computer control fell back to another device when the named one was unknown")
	}
	// A named device that turned it off is refused, even though another one allows it.
	hub.report("studio", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{}})
	if id, err := hub.pick("studio", "computer"); err == nil {
		t.Fatalf("control went to %q after the named device turned it off", id)
	}
}

func TestComputerControlIsMacOnlyAndNeedsKnownPermissions(t *testing.T) {
	base := contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{"computer"}}
	if !validClient(base) {
		t.Fatal("a Mac can allow computer control")
	}
	phone := base
	phone.Platform = "ios"
	if validClient(phone) {
		t.Fatal("a phone claimed computer control")
	}
	granted := base
	granted.Permissions = []string{"accessibility", "screenRecording"}
	if !validClient(granted) {
		t.Fatal("known permissions were refused")
	}
	granted.Permissions = []string{"fullDisk"}
	if validClient(granted) {
		t.Fatal("an unknown permission was accepted")
	}
}

func TestComputerControlGetsLongerThanASensorRead(t *testing.T) {
	if timeoutFor("computer") <= timeoutFor("location") {
		t.Fatal("computer control should wait longer than a location read")
	}
}

// A Mac that allows computer control is driven end to end: the model names it, the request reaches it,
// and a screenshot answer bigger than the usual 1 MiB limit comes back as a picture.
func TestControlComputerReturnsABigScreenshot(t *testing.T) {
	s := &Server{}
	s.clients.report("local", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{"computer"}})
	stream, _ := s.clients.attach("local")
	defer s.clients.detach("local", stream)
	picture := strings.Repeat("A", 2<<20)
	go func() {
		request := <-stream
		body := `{"output":"Screenshot taken.","images":[{"data":"` + picture + `","mimeType":"image/png"}]}`
		r := httptest.NewRequest("POST", "/client/requests/"+request.ID, strings.NewReader(body))
		r.SetPathValue("id", request.ID)
		s.answerClient(httptest.NewRecorder(), r)
	}()
	tool := &clientTool{server: s, capability: "computer"}
	result, err := tool.Execute(t.Context(), "", json.RawMessage(`{"device":"this device","tool":"get_screen_size","args":{}}`), nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(result.Content) != 2 {
		t.Fatalf("content = %d parts, want text and a picture", len(result.Content))
	}
	if image, ok := result.Content[1].(ai.ImageContent); !ok || len(image.Data) != len(picture) {
		t.Fatalf("picture = %T", result.Content[1])
	}
}

func TestControlComputerMustNameAnAllowedMac(t *testing.T) {
	s := &Server{}
	tool := &clientTool{server: s, capability: "computer"}
	if _, err := tool.Execute(t.Context(), "", json.RawMessage(`{"device":"x","tool":"list_apps"}`), nil); err == nil || !strings.Contains(err.Error(), "Settings > Connections") {
		t.Fatalf("no Mac allows it: %v", err)
	}
	s.clients.report("local", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{"computer"}})
	stream, _ := s.clients.attach("local")
	defer s.clients.detach("local", stream)
	for _, args := range []string{`{"tool":"list_apps"}`, `{"device":"Studio","tool":"list_apps"}`} {
		_, err := tool.Execute(t.Context(), "", json.RawMessage(args), nil)
		if err == nil || !strings.Contains(err.Error(), "this device") {
			t.Fatalf("%s: error %v should list the choices", args, err)
		}
	}
}

// Two computer-control requests for one Mac never run together, so a click and the typing after it keep their order.
func TestComputerRequestsRunOneAtATime(t *testing.T) {
	var hub clientHub
	hub.report("mac", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{"computer"}})
	stream, _ := hub.attach("mac")
	defer hub.detach("mac", stream)
	results := make(chan error, 2)
	for _, id := range []string{"first", "second"} {
		go func() {
			_, err := hub.call(t.Context(), "mac", contract.ClientRequest{ID: id, Capability: "computer", Input: `{}`})
			results <- err
		}()
	}
	first := <-stream
	select {
	case other := <-stream:
		t.Fatalf("%s was sent while %s was still running", other.ID, first.ID)
	case <-time.After(300 * time.Millisecond):
	}
	hub.answer("mac", first.ID, contract.ClientResult{})
	second := <-stream
	hub.answer("mac", second.ID, contract.ClientResult{})
	for range 2 {
		if err := <-results; err != nil {
			t.Fatal(err)
		}
	}
}

// Every relayed request says when the server stops waiting, so a device that wakes late can drop it.
func TestRelayedRequestsCarryAnExpiry(t *testing.T) {
	var hub clientHub
	hub.report("mac", contract.ClientState{Platform: "macos", Timezone: "Asia/Manila", Capabilities: []string{"computer"}})
	stream, _ := hub.attach("mac")
	defer hub.detach("mac", stream)
	go func() {
		_, _ = hub.call(t.Context(), "mac", contract.ClientRequest{ID: "r", Capability: "computer", Input: `{}`})
	}()
	request := <-stream
	if request.ExpiresAt == nil {
		t.Fatal("no expiry")
	}
	left := time.Until(time.UnixMilli(*request.ExpiresAt))
	if left < clientTimeout || left > clientDelivery+computerTimeout+time.Second {
		t.Fatalf("expires in %v, want about the delivery and answer time", left)
	}
}
