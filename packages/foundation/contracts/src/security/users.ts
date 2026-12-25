/*
 * 主机账号域类型与词典。这些是这台机器上的系统账号（/etc/passwd 那一层），
 * 权限与分组沿用 Linux 自己的模型：主组与用户名同名，是否属于管理员组决定能不能提权，
 * 首版不另造枚举分组。root 不在这里——它的登录策略在 SSH 管理页签的 Root 设置里单独管。
 */

export type HostUserStatus = 'active' | 'disabled'

export const HOST_USER_STATUSES = [
  'active',
  'disabled',
] as const satisfies readonly HostUserStatus[]

export const HOST_USER_STATUS_LABELS: Record<HostUserStatus, string> = {
  active: '正常',
  disabled: '已停用',
}

/** 单个账号允许的认证方式。 */
export type HostUserLoginMethod = 'password' | 'key' | 'password-or-key' | 'none'

export const HOST_USER_LOGIN_METHODS = [
  'password',
  'key',
  'password-or-key',
  'none',
] as const satisfies readonly HostUserLoginMethod[]

export const HOST_USER_LOGIN_METHOD_LABELS: Record<HostUserLoginMethod, string> = {
  password: '密码',
  key: '密钥',
  'password-or-key': '密码或密钥',
  none: '禁止登录',
}

export const HOST_USER_ACCOUNT_TYPE_LABELS = {
  regular: '普通用户',
  'ely-agent': 'Ely 专用',
  panel: '面板服务',
  sqlite: 'SQLite 专用',
  build: '构建专用',
  conflict: '身份异常',
} as const
export type HostUserAccountType = keyof typeof HOST_USER_ACCOUNT_TYPE_LABELS

export function isReservedHostUserName(name: string): boolean {
  return ['root', 'ely-agent', 'elysian', 'elysian-sqlite', 'elysian-build'].includes(name)
}

/**
 * 主机账号。状态与登录方式是两个层面的事实：状态说这个账号还能不能使用，
 * 登录方式说允许用哪种方式认证。账号停用后，无论登录方式如何都登录不了。
 */
export type HostUser = {
  id: string
  uid: number
  accountType: HostUserAccountType
  readOnly: boolean
  readOnlyReason: string
  /** 用户名，同时是主组名——Linux 不指定 -g 时就是这么建的。 */
  name: string
  /** 是否属于管理员组，决定能不能提权。 */
  isAdmin: boolean
  loginMethod: HostUserLoginMethod
  status: HostUserStatus
  /** 备注为空时界面显示 —。 */
  note: string | null
  /**
   * 创建时间（ISO）。/etc/passwd 不记录账号创建时间，容器 overlayfs 的 btime 不可靠，
   * 因此真实实现恒为 null（界面显示 —，排序时 null 靠后按名字）；mock 保持种子值。
   */
  createdAt: string | null
}

/**
 * 新建或修改账号的输入。用户名只在创建时确定：Linux 里改名等于新建再迁移，首版不做。
 * password 绝不进命令行，只经 chpasswd 的 stdin 下发。
 */
export type HostUserInput = {
  loginMethod: HostUserLoginMethod
  status: HostUserStatus
  isAdmin: boolean
  note: string | null
  /**
   * 初始或新密码：登录方式含密码时创建必填；更新时留空或 undefined 表示不修改当前密码。
   * mock 侧不消费该字段，行为不变。
   */
  password?: string | null
}

export const HOST_USER_NAME_MAX_LENGTH = 32

/**
 * 用户名判据：沿用 Linux 的取名习惯——小写字母或下划线开头，
 * 其余为小写字母、数字、下划线或连字符，最长 32 个字符。
 * 表单与 mock 侧共用同一判据，不在两处各写一遍。
 */
export function isValidHostUserName(name: string): boolean {
  return name.length <= HOST_USER_NAME_MAX_LENGTH && /^[a-z_][a-z0-9_-]*$/.test(name)
}

/**
 * 主机账号适配接口。mock 实现落内存数据集；Docker 运行时由 HTTP adapter 接通容器内
 * useradd/usermod/userdel/gpasswd/chpasswd 的真实执行（经 /api/security/users 端点），页面不改。
 */
export interface UserAdapter {
  /**
   * 主机账号列表。id 即用户名（Linux 账号名就是它的唯一标识）；真实实现展示普通账号和实际存在的面板专用账号。
   * root 不在其中（它的登录策略在 SSH 页 Root 设置里单独管），
   * nobody 等高 uid 保留账号同样不在。mock 按创建时间倒序，真实实现按名字升序返回。
   */
  list(): Promise<readonly HostUser[]>
  /**
   * 创建账号：用户名按 Linux 取名规则校验且系统不存在（getent passwd 反查为空）；
   * 登录方式含密码时 password 必填，密码只经 chpasswd 的 stdin 下发、绝不进命令行。
   */
  create(input: { name: string } & HostUserInput): Promise<HostUser>
  /**
   * 修改账号：只改认证方式、状态、管理员归属与备注，用户名不动（id 即用户名）；
   * 服务端按 id 反查系统账号，专用账号、反查不到或 uid 越出 1000-60000 一律拒绝。
   */
  update(userId: string, input: HostUserInput): Promise<HostUser>
  /** 删除账号：真实实现执行 userdel 且不带 -r（主目录保留，删除弹窗文案注明）。 */
  remove(userId: string): Promise<void>
  /** 从承载本页签的操作系统重新读取账号列表：真实实现即重读 getent，返回同步后的账号总数。 */
  syncFromSystem(): Promise<{ total: number }>
}
