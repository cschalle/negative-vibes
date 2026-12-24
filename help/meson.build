# Mallard pages for Yelp. Each manual uses the same topic IDs.
help_pages = [
  'colour', 'detail', 'dust', 'export', 'film-types', 'getting-started',
  'google-photos', 'immich', 'index', 'metadata', 'orientation', 'preferences',
  'preview-and-frames', 'profiles', 'scanning', 'shortcuts', 'tone', 'troubleshooting',
]
foreach locale : ['C', 'ca', 'es']
  foreach page : help_pages
    install_data(
      locale / '@0@.page'.format(page),
      install_dir: get_option('datadir') / 'help' / locale / meson.project_name(),
    )
  endforeach
endforeach
