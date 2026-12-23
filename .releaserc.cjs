module.exports = {
  branches: ['main'],
  tagFormat: 'v${version}',
  plugins: [
    './scripts/release-plugin.cjs',
    // The version comes from release-plugin.cjs; the notes read the same headers, `!` included.
    ['@semantic-release/release-notes-generator', {
      preset: 'conventionalcommits',
      parserOpts: {
        headerPattern: /^(\w*)(?:\(([^()]*)\))?!?: (.*)$/,
        breakingHeaderPattern: /^(\w*)(?:\(([^()]*)\))?!: (.*)$/,
        noteKeywords: ['BREAKING CHANGE:', 'BREAKING-CHANGE:']
      }
    }],
    ['@semantic-release/git', {
      assets: ['Cargo.toml', 'Cargo.lock', 'fuzz/Cargo.lock', 'README.md', 'docs/GROUPS.md', 'web/docs/index.html', 'deploy/compose.yml'],
      message: 'chore(release): ${nextRelease.version} [skip ci]'
    }],
    ['@semantic-release/github', {
      assets: ['dist/nuee-*', 'dist/SHA256SUMS'],
      successComment: false,
      failComment: false,
      failTitle: false,
      releasedLabels: false
    }]
  ]
};
