package model

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"sync"
	"testing"
)

type rustWireCase struct {
	Name       string
	Format     string
	Provider   string
	Choice     string
	Reasoning  string
	History    bool
	OmitResult bool
	Progress   string
	Stream     bool
	BaseV1     bool
	RetryAfter string
	Status     int
	Body       string
	Expected   string
}

type rustWireRequest struct {
	Path       string          `json:"path"`
	Method     string          `json:"method"`
	Accept     string          `json:"accept"`
	Type       string          `json:"contentType"`
	Authorized bool            `json:"authorized"`
	Body       json.RawMessage `json:"body"`
}

type rustWireProblem struct {
	Status        int    `json:"status"`
	Code          string `json:"code"`
	Message       string `json:"message"`
	Retryable     bool   `json:"retryable"`
	RetryAfter    int    `json:"retryAfter"`
	CorrectionKey string `json:"correctionKey"`
}

type rustWireReceipt struct {
	Requests  []rustWireRequest `json:"requests"`
	Response  *Response         `json:"response"`
	Error     *rustWireProblem  `json:"error"`
	Arguments []string          `json:"arguments"`
	Reasoning []string          `json:"reasoning"`
	Content   []string          `json:"content"`
}

func TestRustModelWireFixtures(t *testing.T) {
	raw, err := os.ReadFile("/fixtures/model-wire.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixtures []rustWireCase
	if err = json.Unmarshal(raw, &fixtures); err != nil {
		t.Fatal(err)
	}
	for _, fixture := range fixtures {
		t.Run(fixture.Name, func(t *testing.T) { rustModelWireCase(t, fixture) })
	}
}

func rustModelWireCase(t *testing.T, fixture rustWireCase) {
	const key = "fixture-provider-key"
	var mu sync.Mutex
	observed := []rustWireRequest{}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			t.Error(err)
		}
		auth := r.Header.Get("Authorization") == "Bearer "+key && r.Header.Get("x-api-key") == "" && r.Header.Get("anthropic-version") == ""
		if fixture.Format == FormatAnthropicMessages {
			auth = r.Header.Get("x-api-key") == key && r.Header.Get("anthropic-version") == "2023-06-01" && r.Header.Get("Authorization") == ""
		}
		mu.Lock()
		observed = append(observed, rustWireRequest{r.URL.Path, r.Method, r.Header.Get("Accept"), r.Header.Get("Content-Type"), auth, raw})
		mu.Unlock()
		if !auth {
			t.Error("provider authentication did not match the selected protocol")
		}
		if fixture.Stream {
			w.Header().Set("Content-Type", "text/event-stream; charset=utf-8")
		} else {
			w.Header().Set("Content-Type", "application/json")
		}
		if fixture.RetryAfter != "" {
			w.Header().Set("Retry-After", fixture.RetryAfter)
		}
		if fixture.Status == 307 {
			w.Header().Set("Location", "/unexpected-redirect")
		}
		if fixture.Status != 0 {
			w.WriteHeader(fixture.Status)
		}
		_, _ = io.WriteString(w, fixture.Body)
	}))
	defer server.Close()
	provider := fixture.Provider
	if provider == "" {
		provider = ProviderOpenAICompatible
	}
	profile := Profile{Model: "fixture-model", BaseURL: server.URL, Credential: key, Provider: provider, APIFormat: fixture.Format,
		ContextTokens: 8192, OutputTokens: 1024, Active: true,
		Capabilities: Capabilities{Text: true, Tools: true, Image: true, Source: "fixture", ReasoningLevels: []string{"low", "high"}}}
	if fixture.BaseV1 {
		profile.BaseURL += "/v1"
	}
	if provider != ProviderZhipu {
		profile.Capabilities.ReasoningLevels = append(profile.Capabilities.ReasoningLevels, "disabled")
	}
	request := Request{MaxTokens: 128, ReasoningLevel: fixture.Reasoning, ToolChoice: fixture.Choice,
		Messages: []Message{{Role: "system", Content: "系统"}, {Role: "user", Content: "问题"}},
		Tools:    []Tool{{Name: "lookup", Description: "lookup fixture", Parameters: json.RawMessage(`{"type":"object","properties":{"id":{"type":"integer"}}}`)}}}
	if fixture.History {
		request.Messages[1].Images = []ImagePart{{MimeType: "image/jpeg", Data: []byte{0, 1, 2}}}
		request.Messages = append(request.Messages, Message{Role: "assistant", ToolCalls: []ToolCall{{ID: "old-call", Name: "lookup", Arguments: json.RawMessage(`{"id":9007199254740993}`)}}})
		if !fixture.OmitResult {
			request.Messages = append(request.Messages, Message{Role: "tool", ToolCallID: "old-call"}, Message{Role: "user", Content: "继续"})
		}
	}
	receipt := rustWireReceipt{Arguments: []string{}, Reasoning: []string{}, Content: []string{}}
	if fixture.Progress == "both" {
		request.OnReasoning = func(value string) { receipt.Reasoning = append(receipt.Reasoning, value) }
	}
	if fixture.Progress != "" {
		request.OnContent = func(value string) { receipt.Content = append(receipt.Content, value) }
	}
	result, err := NewClient(server.Client()).Complete(context.Background(), profile, request)
	if err == nil {
		if fixture.Expected != "" {
			t.Fatal("expected failure", fixture.Expected)
		}
		receipt.Response = &result
		for _, call := range result.ToolCalls {
			receipt.Arguments = append(receipt.Arguments, string(call.Arguments))
		}
	} else {
		var problem *Error
		if !errors.As(err, &problem) || problem.Code != fixture.Expected {
			t.Fatalf("wrong failure %v, want %v", err, fixture.Expected)
		}
		receipt.Error = &rustWireProblem{problem.Status, problem.Code, problem.Message, problem.Retryable, problem.RetryAfterSeconds, problem.CorrectionKey}
	}
	mu.Lock()
	receipt.Requests = observed
	encoded, err := json.Marshal(receipt)
	mu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	fmt.Printf("model-wire-receipt %s %s\n", fixture.Name, encoded)
}
