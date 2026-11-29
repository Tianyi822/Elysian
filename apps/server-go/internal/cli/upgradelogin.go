package cli

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"

	"elysian/server/internal/cli/client"
	"elysian/server/internal/cli/termui"
	"github.com/charmbracelet/bubbles/textinput"
	tea "github.com/charmbracelet/bubbletea"
)

func upgradeBackend(status panelStatus) (string, error) {
	switch status.kind {
	case panelReachable:
		return status.baseURL, nil
	case panelNotRunning:
		return "", &client.Error{Kind: client.KindNotRunning, Message: "面板后端连接被拒绝", Hint: client.HintFor(client.KindNotRunning)}
	default:
		message := "无法连接面板后端"
		if status.detail != "" {
			message += "：" + status.detail
		}
		return "", &client.Error{Kind: client.KindUnreachable, Message: message, Hint: client.HintFor(client.KindUnreachable)}
	}
}

func authenticateUpgrade(ctx context.Context, stdin *os.File, stdout io.Writer, store *cliStore, discover func(context.Context) panelStatus) (*client.Client, error) {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	m := upgradeLogin{ctx: ctx, store: store, discover: discover, width: 78, busy: true}
	for i := range m.fields {
		m.fields[i] = textinput.New()
		m.fields[i].Prompt = ""
		m.fields[i].Width = 58
	}
	m.fields[0].SetValue("admin")
	m.fields[0].CursorEnd()
	m.fields[1].EchoMode = textinput.EchoPassword
	m.fields[1].EchoCharacter = '•'
	program := tea.NewProgram(m, tea.WithoutSignalHandler(), tea.WithInput(stdin), tea.WithOutput(stdout))
	// Quit lets Bubble Tea join the terminal reader before closing its descriptors.
	stop := context.AfterFunc(ctx, program.Quit)
	defer stop()
	final, err := program.Run()
	if err != nil {
		return nil, err
	}
	result := final.(upgradeLogin)
	if result.interrupted || ctx.Err() != nil {
		return nil, tea.ErrInterrupted
	}
	if result.authenticated {
		return result.api, nil
	}
	return nil, nil
}

type upgradeLogin struct {
	ctx           context.Context
	store         *cliStore
	discover      func(context.Context) panelStatus
	api           *client.Client
	authenticated bool
	interrupted   bool
	fields        [2]textinput.Model
	focus, width  int
	busy          bool
	err           error
}

type upgradeProbeResult struct {
	api          *client.Client
	discardSaved bool
	err          error
}

type upgradeLoginResult struct{ err error }

func (m upgradeLogin) Init() tea.Cmd {
	return func() tea.Msg {
		baseURL, err := upgradeBackend(m.discover(m.ctx))
		if err != nil {
			return upgradeProbeResult{err: err}
		}
		api := client.New(baseURL)
		saved, _ := m.store.ReadSession()
		if saved.Cookie != "" {
			api.SetSessionCookie(saved.Cookie)
			valid, err := api.ProbeSession(m.ctx)
			var rejection *client.Error
			if err != nil && !(errors.As(err, &rejection) && rejection.Kind == client.KindUnauthorized) {
				return upgradeProbeResult{err: err}
			}
			if !valid {
				api.SetSessionCookie("")
				return upgradeProbeResult{api: api, discardSaved: true}
			}
		}
		return upgradeProbeResult{api: api}
	}
}

func (m upgradeLogin) Update(msg tea.Msg) (tea.Model, tea.Cmd) {
	switch msg := msg.(type) {
	case tea.WindowSizeMsg:
		m.width = max(1, msg.Width)
		for i := range m.fields {
			m.fields[i].Width = max(1, min(72, m.width)-14)
		}
		return m, nil
	case upgradeProbeResult:
		m.api, m.err, m.busy = msg.api, msg.err, false
		if msg.discardSaved {
			_ = m.store.ClearSession()
		}
		if m.api != nil {
			if m.api.SessionCookie() != "" {
				m.authenticated = true
				return m, tea.Quit
			}
			return m, m.fields[m.focus].Focus()
		}
		return m, nil
	case upgradeLoginResult:
		m.err, m.busy = msg.err, false
		if msg.err != nil {
			return m, nil
		}
		if err := m.store.WriteSession(StoredSession{BaseURL: m.api.BaseURL(), Cookie: m.api.SessionCookie()}); err != nil {
			m.err = fmt.Errorf("保存 CLI 登录失败：%w", err)
			return m, nil
		}
		m.fields[1].Reset()
		m.authenticated = true
		return m, tea.Quit
	case tea.KeyMsg:
		switch msg.String() {
		case "ctrl+c":
			m.interrupted = true
			return m, tea.Quit
		case "esc":
			return m, tea.Quit
		}
		if m.busy {
			return m, nil
		}
		if m.api == nil {
			if msg.String() == "r" {
				m.err, m.busy = nil, true
				return m, m.Init()
			}
			return m, nil
		}
		switch msg.String() {
		case "tab", "down", "shift+tab", "up":
			m.fields[m.focus].Blur()
			if msg.String() == "tab" || msg.String() == "down" {
				m.focus = 1
			} else {
				m.focus = 0
			}
			return m, m.fields[m.focus].Focus()
		case "enter":
			username, password := m.fields[0].Value(), m.fields[1].Value()
			if username == "" || password == "" {
				m.err = errors.New("请输入用户名与密码")
				return m, nil
			}
			m.err, m.busy = nil, true
			return m, func() tea.Msg {
				return upgradeLoginResult{err: m.api.Login(m.ctx, username, password)}
			}
		}
		m.err = nil
	}
	if m.api != nil && !m.busy {
		var cmd tea.Cmd
		m.fields[m.focus], cmd = m.fields[m.focus].Update(msg)
		return m, cmd
	}
	return m, nil
}

func (m upgradeLogin) View() string {
	if m.authenticated {
		return ""
	}
	header := termui.Header("面板更新 · 登录", "", m.width)
	if m.api == nil && m.busy {
		return header + termui.Hints("正在连接面板…", m.width)
	}
	if m.api == nil {
		return header + m.errorView() + "\n" + termui.Hints("r 重试 · Esc 返回 · Ctrl+C 退出", m.width)
	}
	width := min(72, m.width)
	labels := [2]string{"用户名  ", "密码    "}
	labels[m.focus] = termui.Accent.Render(labels[m.focus])
	fields := labels[0] + m.fields[0].View() + "\n" + labels[1] + m.fields[1].View()
	body := termui.Fit(termui.Panel("管理员登录", fields, width, true), m.width)
	if m.busy {
		return header + body + "\n" + termui.Hints("正在登录…", m.width)
	}
	return header + body + "\n" + m.errorView() + termui.Hints("Enter 登录 · Tab 切换字段 · Esc 返回", m.width)
}

func (m upgradeLogin) errorView() string {
	if m.err == nil {
		return ""
	}
	detail := m.err.Error()
	var remote *client.Error
	if errors.As(m.err, &remote) {
		if remote.RetryAfter > 0 {
			detail += fmt.Sprintf(" · 请在 %d 秒后重试", remote.RetryAfter)
		}
		if remote.Kind != client.KindUnauthorized && remote.Hint != "" {
			detail += "\n" + remote.Hint
		}
	}
	return termui.Hints(termui.Safe(detail), m.width) + "\n"
}
