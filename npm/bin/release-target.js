'use strict';

function releaseTarget(platform, arch) {
  const target = {
    'darwin:x64': ['macos', 'x86_64'],
    'darwin:arm64': ['macos', 'aarch64'],
    'win32:x64': ['windows', 'x64'],
    'win32:arm64': ['windows', 'arm64'],
    'linux:x64': ['linux', 'x64'],
  }[platform + ':' + arch];

  if (!target) throw new Error('No published SkillDo CLI for ' + platform + '/' + arch);
  const [os, assetArch] = target;
  const windows = os === 'windows';
  return {
    platform: os,
    archive: 'skilldo-cli-' + os + '-' + assetArch + (windows ? '.zip' : '.tar.gz'),
    binary: 'skilldo-' + os + '-' + assetArch + (windows ? '.exe' : ''),
  };
}

function releaseUrls(repo, version) {
  if (!/^[\w.-]+\/[\w.-]+$/.test(repo) || repo.split('/').some(part => part === '.' || part === '..') || !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
    throw new Error('Invalid SkillDo release repository or version');
  }
  const tag = 'v' + version;
  const releases = 'https://github.com/' + repo + '/releases';
  const apiBase = 'https://api.github.com/repos/' + repo;
  return {
    download: releases + '/download/' + tag,
    release: releases + '/tag/' + tag,
    api: apiBase + '/releases/tags/' + tag,
    assetApi: apiBase + '/releases/assets/',
    tag,
  };
}

module.exports = { releaseTarget, releaseUrls };
