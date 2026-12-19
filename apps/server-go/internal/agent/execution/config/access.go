package config

// CloneAccessScope 防止配置与公开响应同派发授权共享
// 可变切片。
func CloneAccessScope(scope *AccessScope) *AccessScope {
	if scope == nil {
		return nil
	}
	return &AccessScope{Directories: append([]Directory{}, scope.Directories...), Network: append([]NetworkEndpoint{}, scope.Network...), PrivateCIDRs: append([]string{}, scope.PrivateCIDRs...)}
}

// ValidateAccessDeclaration 只检查形状与禁止路径。解析
// 实际挂载根并核对目录事实仍由派发关卡负责。
func ValidateAccessDeclaration(scope AccessScope) error {
	if len(scope.Directories) > 16 {
		return problem(400, "execution_invalid_grant", "运行需求最多声明 16 个目录")
	}
	g := Grant{Name: "运行需求", Enabled: true, Directories: scope.Directories, Network: scope.Network, PrivateCIDRs: scope.PrivateCIDRs}
	return validateGrantShape(g, "")
}

func (s *Store) ValidateAccess(scope AccessScope) error {
	return ValidateGrant(Grant{Name: "运行需求", Enabled: true, Directories: scope.Directories, Network: scope.Network, PrivateCIDRs: scope.PrivateCIDRs}, s.mountRoot)
}
