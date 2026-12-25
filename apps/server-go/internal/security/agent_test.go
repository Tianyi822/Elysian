package security

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
)

func TestAgentSecurityNeverProjectsKeyMaterialOrUserNotes(t *testing.T) {
	secret := "DO_NOT_EXPOSE_MATERIAL"
	ssh := &fakeSshAPI{rootAuth: SshRootAuth{Policy: "prohibit-password", Key: &SshRootKey{Algorithm: "ed25519", Fingerprint: "SHA256:fingerprint", PublicKey: secret, PrivateKey: &secret}}}
	users := &fakeUsersAPI{users: []HostUser{{UID: 1001, ID: "1001", Name: "operator", Note: &secret}}}
	calls := 0
	facade := NewAgentFacade(Deps{Available: true, ssh: ssh, users: users, AgentAuthorize: func(context.Context) error { calls++; return nil }})
	for _, call := range []func(context.Context) (any, error){facade.Snapshot, facade.Users} {
		value, err := call(context.Background())
		if err != nil {
			t.Fatal(err)
		}
		raw, _ := json.Marshal(value)
		if strings.Contains(string(raw), secret) {
			t.Fatalf("key or note leaked: %s", raw)
		}
	}
	if calls != 2 {
		t.Fatalf("authorization calls=%d", calls)
	}
	if _, err := NewAgentFacade(Deps{Available: true, ssh: ssh, users: users}).Snapshot(context.Background()); err == nil {
		t.Fatal("missing authority accepted")
	}
}

func TestAgentUsersKeepsOriginalScopeAndShape(t *testing.T) {
	users := &fakeUsersAPI{users: []HostUser{
		{UID: 998, Name: "ely-agent", AccountType: "ely-agent", ReadOnly: true},
		{UID: 2001, Name: "elysian-sqlite", ID: "elysian-sqlite", AccountType: "sqlite", ReadOnly: true, ReadOnlyReason: "专用账号", LoginMethod: "none", Status: "active"},
	}}
	facade := NewAgentFacade(Deps{Available: true, ssh: &fakeSshAPI{}, users: users, AgentAuthorize: func(context.Context) error { return nil }})
	value, err := facade.Users(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(value)
	if err != nil || string(raw) != `{"truncated":false,"users":[{"id":"elysian-sqlite","name":"elysian-sqlite","isAdmin":false,"loginMethod":"none","status":"active","note":null,"createdAt":null}]}` {
		t.Fatalf("模型回执范围或字段改变：%s %v", raw, err)
	}
}
