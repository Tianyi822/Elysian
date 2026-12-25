import { messageHistoryText } from '../../test/messageHistory'
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it } from 'vitest'
import type { HostUserInput } from '@elysian/contracts'
import { SEED_HOST_USERS } from '../../adapters/mock/usersData'
import { useUsersStore } from '../../stores/usersStore'
import { renderApp } from '../../test/renderApp'
import { openSshTab, resetSshPanel, securityTab, userSessions } from '../../test/sshPanel'

/**
 * 用户管理页签的端到端行为：主机账号表格、创建、修改、删除与四状态。
 * 数据走默认 mock 数据集，不另造假数据。
 */

beforeEach(async () => {
  await resetSshPanel()
})

function usersPanel(): HTMLElement {
  return screen.getByRole('region', { name: '主机账号表' })
}

/** 表格的数据行（去掉表头）。 */
function userRows(): HTMLElement[] {
  const table = within(usersPanel()).getByRole('table')
  return within(table).getAllByRole('row').slice(1)
}

async function openUsersTab(gateway = userSessions().gateway) {
  return openSshTab(gateway, '用户管理')
}

describe('用户管理页签', () => {
  it('展示系统身份与只读原因，全选只覆盖普通账号', async () => {
    const user = await openUsersTab()
    const row = userRows().find(item => item.textContent?.includes('UID 998'))!
    expect(within(row).getByText('Ely 专用')).toBeInTheDocument()
    expect(within(row).getByRole('img', { name: /ely-agent 只读.*宿主命令/ })).toBeInTheDocument()
    expect(within(row).queryByRole('button')).toBeNull()
    expect(within(row).queryByRole('checkbox')).toBeNull()
    await user.click(screen.getByRole('checkbox', { name: '全选已加载的匹配行' }))
    expect(within(usersPanel()).getAllByRole('checkbox', { checked: true })).toHaveLength(9)
    expect(within(row).queryByRole('checkbox')).toBeNull()
  })

  it('仅有专用账号时仍显示，搜索类型后无全选入口', async () => {
    const user = await openUsersTab()
    await user.type(screen.getByLabelText('搜索用户名、UID、类型或备注'), 'SQLite 专用')
    await waitFor(() => expect(userRows()).toHaveLength(1))
    expect(within(usersPanel()).getByText('UID 2001')).toBeInTheDocument()
    expect(within(usersPanel()).queryByRole('checkbox')).toBeNull()
  })

  it('按创建时间倒序列出种子账号：用户名、权限组、登录方式、状态与备注', async () => {
    await openUsersTab()

    // 测试跑在宿主机演示态（非 Docker）：工具栏明示「演示数据」，与防火墙/SSH 面板同一标识。
    const demoBadge = screen.getByText('演示数据')
    expect(demoBadge.closest('[role="status"]')).not.toBeNull()

    const table = within(usersPanel()).getByRole('table')
    expect(within(table).getAllByRole('columnheader').map((cell) => cell.textContent).filter(Boolean)).toEqual([
      '用户名',
      '权限组',
      '登录方式',
      '状态',
      '备注',
      '操作',
    ])

    const rows = userRows()
    expect(rows).toHaveLength(SEED_HOST_USERS.length)
    expect(rows.map((row) => row.children[1]?.querySelector('span')?.textContent)).toEqual([
      'deploy',
      'monitor',
      'lisi',
      'wangwu',
      'zhangsan',
      'ops',
      'backup',
      'audit', 'ely-agent', 'elysian', 'elysian-sqlite',
    ])
    // 权限组：主组与用户名同名，管理员另加标记
    expect(rows[3]?.children[2]?.textContent).toContain('wangwu')
    expect(rows[5]?.children[2]?.textContent).toContain('管理员')
    // 状态不靠颜色单独表达；备注为空显示 —
    expect(within(rows[4] as HTMLElement).getByText('已停用')).toBeInTheDocument()
    expect(rows[2]?.children[5]?.textContent).toBe('—')
    expect(within(usersPanel()).queryByText(/^\d+ 行$/)).not.toBeInTheDocument()
    const actions = within(usersPanel()).getByRole('group', { name: '用户操作' })
    expect(within(actions).getByRole('button', { name: '创建用户' })).toBeEnabled()
    expect(within(actions).getByRole('button', { name: '从系统同步账号' })).toBeEnabled()

    expect(within(rows[0] as HTMLElement).getByRole('checkbox', { name: '选择 deploy' })).toBeInTheDocument()
  })

  it('搜索：按用户名与备注过滤，无结果给空态', async () => {
    const user = await openUsersTab()
    const input = screen.getByLabelText('搜索用户名、UID、类型或备注')

    await user.type(input, '运维')
    await waitFor(() => expect(userRows()).toHaveLength(1))
    expect(userRows()[0]?.children[1]?.querySelector('span')?.textContent).toBe('wangwu')
    expect(within(usersPanel()).queryByText(/^\d+ 行$/)).not.toBeInTheDocument()

    await user.clear(input)
    await user.type(input, 'BACKUP')
    await waitFor(() => expect(userRows()).toHaveLength(1))
    expect(userRows()[0]?.children[1]?.querySelector('span')?.textContent).toBe('backup')

    await user.clear(input)
    await user.type(input, '不存在的人')
    expect(await within(usersPanel()).findByText('没有匹配的用户')).toBeInTheDocument()
    await user.click(within(usersPanel()).getByRole('button', { name: '清除搜索' }))
    expect(userRows()).toHaveLength(SEED_HOST_USERS.length)
  })

  it('从系统同步账号：忙碌态可见，完成后刷新列表并发 mock 通知', async () => {
    const user = await openUsersTab()
    useUsersStore.setState({ users: [] })

    await user.click(screen.getByRole('button', { name: '从系统同步账号' }))

    // 同步中按钮换成忙碌态，完成后列表按同步结果重新读回来
    expect(await screen.findByRole('button', { name: '正在从系统同步账号' })).toBeInTheDocument()
    await waitFor(() => expect(userRows()).toHaveLength(SEED_HOST_USERS.length))
    await waitFor(() => expect(messageHistoryText('status')).toContain(
      `已从系统同步账号，当前共 ${SEED_HOST_USERS.length} 个（mock，待接入真实执行）`,
    ))
  })

  it('创建用户：用户名按 Linux 规则就地校验，成功后入表并发 mock 通知', async () => {
    const user = await openUsersTab()

    await user.click(screen.getByRole('button', { name: '创建用户' }))
    const dialog = await screen.findByRole('dialog', { name: '创建用户' })
    expect(dialog.textContent).toContain('演示 · 待接入真实执行')
    // 演示态底部说明如实声明只改演示数据集
    expect(within(dialog).getByText('只改演示数据集。')).toBeInTheDocument()

    // 大写字母不合 Linux 取名规则；重名同样就地报错，都不发请求
    await user.type(within(dialog).getByLabelText(/用户名/), 'ChenYi')
    await user.click(within(dialog).getByRole('button', { name: '创建用户' }))
    expect(within(dialog).getByText(/用户名只能用小写字母/)).toBeInTheDocument()
    expect(useUsersStore.getState().users).toHaveLength(SEED_HOST_USERS.length)

    await user.clear(within(dialog).getByLabelText(/用户名/))
    await user.type(within(dialog).getByLabelText(/用户名/), 'lisi')
    await user.click(within(dialog).getByRole('button', { name: '创建用户' }))
    expect(within(dialog).getByText('用户名已存在：lisi')).toBeInTheDocument()

    await user.clear(within(dialog).getByLabelText(/用户名/))
    await user.type(within(dialog).getByLabelText(/用户名/), 'chenyi')
    await user.click(within(dialog).getByRole('button', { name: '创建用户' }))

    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: '创建用户' })).not.toBeInTheDocument(),
    )
    // 新账号排在第一条，摘要同步
    expect(userRows()[0]?.children[1]?.querySelector('span')?.textContent).toBe('chenyi')
    expect(userRows()).toHaveLength(SEED_HOST_USERS.length + 1)
    expect(messageHistoryText('status')).toContain(
      '账号 chenyi 已创建（mock，待接入真实执行）',
    )
  })

  it('修改账号：用户名只读，登录方式与状态可改，保存后行内可见并发通知', async () => {
    const user = await openUsersTab()

    await user.click(within(usersPanel()).getByRole('button', { name: '修改 backup' }))
    const dialog = await screen.findByRole('dialog', { name: '修改账号 backup' })
    expect(within(dialog).getByLabelText(/用户名/)).toHaveAttribute('readonly')

    await user.click(within(dialog).getByRole('button', { name: '密码或密钥' }))
    await user.click(within(dialog).getByRole('button', { name: '已停用' }))
    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))

    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: '修改账号 backup' })).not.toBeInTheDocument(),
    )
    const backupRow = userRows().find((row) => row.children[1]?.querySelector('span')?.textContent === 'backup')
    expect(backupRow?.textContent).toContain('密码或密钥')
    expect(within(backupRow as HTMLElement).getByText('已停用')).toBeInTheDocument()
    expect(messageHistoryText('status')).toContain(
      '账号 backup 已改为「密码或密钥」· 已停用（mock，待接入真实执行）',
    )
  })

  it('创建用户：登录方式含密码时密码字段出现，留空就地拦截；强度彩条与明暗切换和 Root 密码同款，password 随创建透传', async () => {
    const creates: ({ name: string } & HostUserInput)[] = []
    const { gateway, users: base } = userSessions({
      create: (input) => {
        creates.push(input)
        return base.create(input)
      },
    })
    const user = await openUsersTab(gateway)

    await user.click(screen.getByRole('button', { name: '创建用户' }))
    const dialog = await screen.findByRole('dialog', { name: '创建用户' })

    // 默认登录方式「密钥」：密码字段不出现
    expect(within(dialog).queryByLabelText(/初始密码/)).not.toBeInTheDocument()

    // 用户名先填好，再切到「密码」：字段出现且必填；留空提交被就地拦下，不发任何请求
    await user.type(within(dialog).getByLabelText(/用户名/), 'chenyi')
    await user.click(within(dialog).getByRole('button', { name: '密码' }))
    const input = within(dialog).getByLabelText(/初始密码/)
    await user.click(within(dialog).getByRole('button', { name: '创建用户' }))
    expect(within(dialog).getByText('登录方式含密码时必须填写初始密码')).toBeInTheDocument()
    expect(creates).toHaveLength(0)
    expect(useUsersStore.getState().users).toHaveLength(SEED_HOST_USERS.length)

    // 明暗切换：默认掩码，点眼睛变明文再点回；图标表达当前状态（掩码闭眼、明文睁眼）
    expect(input).toHaveAttribute('type', 'password')
    await user.click(within(dialog).getByRole('button', { name: '显示密码' }))
    expect(input).toHaveAttribute('type', 'text')
    await user.click(within(dialog).getByRole('button', { name: '隐藏密码' }))
    expect(input).toHaveAttribute('type', 'password')

    // 强度走三段彩条并联动输入框描边——客户端只是预览，服务端复验是权威
    await user.type(input, 'abcdefgh')
    expect(within(dialog).getByRole('meter', { name: '密码强度：弱' })).toHaveAttribute('aria-valuenow', '1')
    expect(input.className).toContain('border-danger')
    await user.clear(input)
    await user.type(input, 'Elysian#2026Root')
    expect(within(dialog).getByRole('meter', { name: '密码强度：强' })).toHaveAttribute('aria-valuenow', '3')
    expect(input.className).toContain('border-success')

    await user.click(within(dialog).getByRole('button', { name: '创建用户' }))

    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: '创建用户' })).not.toBeInTheDocument(),
    )
    expect(creates).toHaveLength(1)
    expect(creates[0]).toMatchObject({ name: 'chenyi', password: 'Elysian#2026Root' })
    expect(userRows()[0]?.children[1]?.querySelector('span')?.textContent).toBe('chenyi')
  })

  it('修改账号：编辑时密码留空即不发送该字段，填了才随保存透传；不含密码的登录方式不带密码', async () => {
    const updates: { userId: string; input: HostUserInput }[] = []
    const { gateway, users: base } = userSessions({
      update: (userId, input) => {
        updates.push({ userId, input })
        return base.update(userId, input)
      },
    })
    const user = await openUsersTab(gateway)

    // backup 种子是「禁止登录」：切到「密钥」密码字段仍不出现，保存不带 password 键
    await user.click(within(usersPanel()).getByRole('button', { name: '修改 backup' }))
    let dialog = await screen.findByRole('dialog', { name: '修改账号 backup' })
    await user.click(within(dialog).getByRole('button', { name: '密钥' }))
    expect(within(dialog).queryByLabelText(/新密码/)).not.toBeInTheDocument()
    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: '修改账号 backup' })).not.toBeInTheDocument(),
    )
    expect(updates[0]).toMatchObject({ userId: 'user-backup' })
    expect('password' in updates[0]!.input).toBe(false)

    // 切到「密码或密钥」：字段出现但不带必填标记，占位说明留空即不改；留空保存仍不带该字段
    await user.click(within(usersPanel()).getByRole('button', { name: '修改 backup' }))
    dialog = await screen.findByRole('dialog', { name: '修改账号 backup' })
    await user.click(within(dialog).getByRole('button', { name: '密码或密钥' }))
    const input = within(dialog).getByLabelText('新密码')
    expect(input).toHaveAttribute('placeholder', '留空表示不修改当前密码')
    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: '修改账号 backup' })).not.toBeInTheDocument(),
    )
    expect(updates[1]).toMatchObject({ userId: 'user-backup' })
    expect('password' in updates[1]!.input).toBe(false)

    // 再改一次：填了新密码，password 随保存请求透传
    await user.click(within(usersPanel()).getByRole('button', { name: '修改 backup' }))
    dialog = await screen.findByRole('dialog', { name: '修改账号 backup' })
    await user.type(within(dialog).getByLabelText(/新密码/), 'Elysian#2026Root')
    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: '修改账号 backup' })).not.toBeInTheDocument(),
    )
    expect(updates[2]).toMatchObject({
      userId: 'user-backup',
      input: { password: 'Elysian#2026Root' },
    })
  })

  it('删除账号：确认弹窗里取消不动数据，确认后行消失并发通知', async () => {
    const user = await openUsersTab()

    await user.click(within(usersPanel()).getByRole('button', { name: '删除 zhangsan' }))
    const dialog = await screen.findByRole('dialog', { name: '确认删除账号「zhangsan」？' })
    // 演示态确认文案如实声明只动演示数据集，不碰真实系统账号
    expect(within(dialog).getByText(/这一步不会触碰任何真实系统账号/)).toBeInTheDocument()
    await user.click(within(dialog).getByRole('button', { name: '取消' }))
    expect(userRows()).toHaveLength(SEED_HOST_USERS.length)

    await user.click(within(usersPanel()).getByRole('button', { name: '删除 zhangsan' }))
    await user.click(
      within(
        await screen.findByRole('dialog', { name: '确认删除账号「zhangsan」？' }),
      ).getByRole('button', { name: '确认删除' }),
    )

    await waitFor(() => expect(userRows()).toHaveLength(SEED_HOST_USERS.length - 1))
    expect(within(usersPanel()).queryByText('zhangsan')).not.toBeInTheDocument()
    expect(messageHistoryText('status')).toContain(
      '账号 zhangsan 已删除（mock，待接入真实执行）',
    )
  })

  it('没有账号时给空态，而不是一张空表', async () => {
    const { gateway } = userSessions({ list: async () => [] })
    await openUsersTab(gateway)

    expect(within(usersPanel()).getByText('暂无可显示的主机账号')).toBeInTheDocument()
    expect(within(usersPanel()).queryByText(/^\d+ 行$/)).not.toBeInTheDocument()
    const table = within(usersPanel()).getByRole('table')
    const rows = within(table).getAllByRole('row')
    expect(rows).toHaveLength(1)
  })

  it('读取失败给错误态与重试，重试成功后内容出现', async () => {
    let calls = 0
    const { gateway, users } = userSessions({
      list: async () => {
        calls += 1
        if (calls === 1) throw new Error('演示用的读取失败')
        return users.list()
      },
    })
    // 错误态下面板不会渲染出表格，因此这里自己点页签，不用等在卡片上
    const user = userEvent.setup()
    renderApp('/security', { gateway })
    await user.click(securityTab('用户管理'))

    const alert = await screen.findByRole('region', { name: '账号数据加载失败' })
    expect(alert).toHaveTextContent('账号数据加载失败')
    expect(alert).toHaveTextContent('演示用的读取失败')

    await user.click(within(alert).getByRole('button', { name: '重试' }))
    expect(await screen.findByRole('region', { name: '主机账号表' })).toBeInTheDocument()
    expect(userRows()).toHaveLength(SEED_HOST_USERS.length)
  })
})
